//! Permission routes — ports of upstream
//! `packages/server/src/handlers/permission.ts` over the canonical
//! `PermissionService` (stark-core). (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/permission.ts):
//! managed-policy statements and the plugin `permission.evaluate`
//! hook are not consulted; agent rules come from Stark's
//! scope-keyed permissions.json. See permission_service.rs.

use super::*;

use stark_core::PermissionService;
use stark_tools::PermissionAskInput;

/// Builds the permission service with its event relay channel.
/// Agent rules resolve from Stark's scope-keyed
/// `.deep_agents/permissions.json` (stark-policy).
pub(crate) fn build_permission_service(
    store: stark_store::ChatStore,
    harness_root: &std::path::Path,
) -> (
    Arc<PermissionService>,
    tokio::sync::broadcast::Receiver<ServerEvent>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(4096);
    let harness_root = harness_root.to_path_buf();
    let service = PermissionService::new(
        store,
        Arc::new(move |scope: &str| {
            stark_policy::PermissionSet::load_for(&harness_root, scope)
                .rules()
                .to_vec()
        }),
        Arc::new(move |event: ServerEvent| {
            let _ = tx.send(event);
        }),
    );
    (service, rx)
}

pub(crate) fn location_not_found(directory: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "LocationNotFoundError",
            "location": {"directory": directory},
            "message": format!("Location not found: {directory}"),
        })),
    )
        .into_response()
}

/// Builds the form service with its event relay channel (same
/// broadcast relay pattern as permissions).
pub(crate) fn build_form_service() -> (
    Arc<stark_core::FormService>,
    tokio::sync::broadcast::Receiver<ServerEvent>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(4096);
    let service = stark_core::FormService::new(Arc::new(move |event: ServerEvent| {
        let _ = tx.send(event);
    }));
    (service, rx)
}

/// `GET /api/form` (upstream `form.list`): location envelope +
/// pending forms.
pub(crate) async fn form_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = aliases::query_directory(&state, &query);
    if !std::path::Path::new(&directory).is_dir() {
        return location_not_found(&directory);
    }
    let project = location_project(&state, &directory);
    let forms: Vec<Value> = state
        .forms
        .list(None)
        .await
        .iter()
        .map(stark_core::FormInfo::to_json)
        .collect();
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": forms,
    }))
    .into_response()
}

fn invalid_request(message: String, field: Option<&str>) -> Response {
    let mut body = json!({
        "_tag": "InvalidRequestError",
        "message": message,
    });
    if let Some(field) = field {
        body["field"] = json!(field);
    }
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn service_unavailable(message: String, service: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "_tag": "ServiceUnavailableError",
            "message": message,
            "service": service,
        })),
    )
        .into_response()
}

/// Resolves the plugin routes' location (upstream location
/// middleware runs before handlers): directory + project envelope
/// parts, or the tagged LocationNotFoundError response.
fn plugin_location(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
) -> Result<(String, Value), Box<Response>> {
    let directory = aliases::query_directory(state, query);
    if !std::path::Path::new(&directory).is_dir() {
        return Err(Box::new(location_not_found(&directory)));
    }
    let project = location_project(state, &directory);
    Ok((directory, project))
}

fn plugin_envelope(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
    data: Value,
) -> Response {
    match plugin_location(state, query) {
        Ok((directory, project)) => Json(json!({
            "location": {"directory": directory, "project": project},
            "data": data,
        }))
        .into_response(),
        Err(response) => *response,
    }
}

/// Stark's plugin inventory in the upstream `Plugin.Info` shape:
/// compiled builtins (always listed active — the home-memory flag
/// gates its effect, not its listing) followed by discovered
/// external plugins. Local JS plugins activate through the
/// `stark-js-host` (Phase 11); load failures list as `failed`
/// with the host's error, and package plugins list as `failed`
/// (no npm installer in this host yet).
fn plugin_inventory_harness(harness: &std::path::Path) -> Vec<Value> {
    let mut plugins = vec![
        json!({
            "id": stark_core::plugins::HOME_MEMORY_PLUGIN_ID,
            "source": {"type": "builtin"},
            "features": {"server": true},
            "state": {"status": "active"},
        }),
        json!({
            "id": stark_core::plugins::GOAL_PLUGIN_ID,
            "source": {"type": "builtin"},
            "features": {"server": true, "rpc": true},
            "state": {"status": "active"},
        }),
    ];
    plugins.extend(discovered_plugins_harness(harness));
    plugins
}

const PLUGIN_PACKAGE_UNSUPPORTED_ERROR: &str =
    "Package plugins are not supported by this server yet";

fn discovered_plugin_failed(source: Value, error: &str) -> Value {
    let digest = stark_store::blob_hash(format!("{source}:{error}").as_bytes());
    json!({
        "source": source,
        "features": {"server": true},
        "state": {
            "status": "failed",
            "error": error,
            "ref": format!("err_{}", &digest[..8]),
        },
    })
}

/// Lexical absolute-path normalization (`.`/`..` resolution without
/// touching the filesystem), for configured local plugin targets.
fn normalize_plugin_path(path: std::path::PathBuf) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether a plugin directory resolves a server/gui entrypoint
/// (upstream `Host.resolve` gate): conventional server/index files
/// at the root, a `gui-experimental` entry, or package.json exports
/// naming `.`/`./server`/`./gui-experimental`.
fn plugin_dir_has_entrypoint(dir: &std::path::Path) -> bool {
    for name in [
        "server.ts",
        "server.js",
        "server.mjs",
        "server.cjs",
        "index.ts",
        "index.js",
        "index.mjs",
        "index.cjs",
    ] {
        if dir.join(name).is_file() {
            return true;
        }
    }
    if dir.join("gui-experimental").exists() {
        return true;
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json"))
        && let Ok(value) = serde_json::from_str::<Value>(&text)
    {
        match value.get("exports") {
            Some(Value::String(_)) => return true,
            Some(Value::Object(exports)) => {
                return exports.contains_key(".")
                    || exports.contains_key("./server")
                    || exports.contains_key("./gui-experimental");
            }
            _ => {}
        }
    }
    false
}

/// `file://` URL to path (upstream `fileURLToPath` approximation:
/// percent-decoding plus Windows drive-letter handling).
fn file_url_to_path(target: &str) -> String {
    let rest = target.strip_prefix("file://").unwrap_or(target);
    let bytes = rest.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                decoded.push(byte);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&decoded).to_string();
    let bytes = decoded.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
        decoded[1..].to_string()
    } else {
        decoded
    }
}

/// Plugin discovery (upstream `PluginSourceDirectory.discover` +
/// config `plugins` operations): scans the harness
/// `.deep_agents/{plugin,plugins}` directories (`.ts`/`.js` files
/// and entrypoint-bearing directories, sorted by target), then
/// applies configured entries from global config documents in
/// order (legacy `plugin` before native `plugins`, like upstream
/// normalize) — `file://` and `./`/`../` targets resolve against
/// the document directory, absolute file targets are dropped
/// (upstream requires directories), bare specs are package
/// targets, selectors (`*`, `prefix.*`) are no-ops until the JS
/// host exists, and `-target` entries disable earlier ones in
/// place. Local plugins then activate through the JS host;
/// failures list with the host error. Package plugins list failed
/// (no npm installer yet).
fn discovered_plugins_harness(harness_root: &std::path::Path) -> Vec<Value> {
    // (key, source json, enabled, options) in operation order;
    // removes disable in place (upstream Map position retention).
    let mut ops: Vec<(String, Value, bool, Value)> = Vec::new();
    fn apply_add(
        ops: &mut Vec<(String, Value, bool, Value)>,
        key: String,
        source: Value,
        options: Value,
    ) {
        if let Some(existing) = ops.iter_mut().find(|(k, _, _, _)| *k == key) {
            existing.1 = source;
            existing.2 = true;
            existing.3 = options;
        } else {
            ops.push((key, source, true, options));
        }
    }
    fn apply_remove(ops: &mut [(String, Value, bool, Value)], key: &str) {
        for (k, _, enabled, _) in ops.iter_mut() {
            if k == key {
                *enabled = false;
            }
        }
    }

    let harness = harness_root.to_path_buf();
    for dir_name in ["plugin", "plugins"] {
        let dir = harness.join(".deep_agents").join(dir_name);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<std::path::PathBuf> =
            entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for target in children {
            let Ok(metadata) = std::fs::metadata(&target) else {
                continue;
            };
            let is_source_file = target
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "ts" || ext == "js");
            if metadata.is_file() && !is_source_file {
                continue;
            }
            if !metadata.is_file() && !metadata.is_dir() {
                continue;
            }
            if metadata.is_dir() && !plugin_dir_has_entrypoint(&target) {
                continue;
            }
            let key = target.to_string_lossy().to_string();
            apply_add(
                &mut ops,
                key,
                json!({"type": "local", "path": target.to_string_lossy()}),
                json!({}),
            );
        }
    }

    for entry in stark_config::document::load_documents(&harness, None) {
        let document_dir = std::path::Path::new(&entry.source)
            .parent()
            .map(std::path::Path::to_path_buf);
        // Upstream normalize order: legacy `plugin` entries first,
        // then native `plugins`.
        let mut specs: Vec<Value> = Vec::new();
        if let Some(legacy) = entry.value.get("plugin").and_then(Value::as_array) {
            specs.extend(legacy.iter().cloned());
        }
        if let Some(plugins) = entry.value.get("plugins").and_then(Value::as_array) {
            specs.extend(plugins.iter().cloned());
        }
        for spec in specs {
            // (raw target, is_tuple_form, configured options)
            let (raw, from_tuple, spec_options) = match &spec {
                Value::String(text) => (text.clone(), false, json!({})),
                Value::Array(items) => match items.first().and_then(Value::as_str) {
                    Some(target) => (
                        target.to_string(),
                        true,
                        items.get(1).cloned().unwrap_or_else(|| json!({})),
                    ),
                    None => continue,
                },
                Value::Object(object) => match object.get("package").and_then(Value::as_str) {
                    Some(target) => (
                        target.to_string(),
                        false,
                        object.get("options").cloned().unwrap_or_else(|| json!({})),
                    ),
                    None => continue,
                },
                _ => continue,
            };
            // Selector specs enable/disable by plugin ID upstream;
            // with no loaded external plugins they are no-ops here.
            if raw == "*" || raw.ends_with(".*") {
                continue;
            }
            let (remove, target) = if from_tuple {
                (false, raw.clone())
            } else {
                match raw.strip_prefix('-') {
                    Some(rest) if !rest.is_empty() => (true, rest.to_string()),
                    Some(_) => continue,
                    None => (false, raw.clone()),
                }
            };
            if target == "*" || target.ends_with(".*") {
                continue;
            }
            // Resolve configured targets like upstream scan().
            let resolved: String = if target.starts_with("file://") {
                file_url_to_path(&target)
            } else if target.starts_with("./") || target.starts_with("../") {
                let base = document_dir.clone().unwrap_or_else(|| harness.clone());
                normalize_plugin_path(base.join(&target))
                    .to_string_lossy()
                    .to_string()
            } else {
                target.clone()
            };
            if remove {
                apply_remove(&mut ops, &resolved);
                continue;
            }
            let target_path = std::path::Path::new(&resolved);
            let is_absolute = target_path.is_absolute();
            if is_absolute && target_path.is_file() {
                // Upstream drops configured absolute files (a plugin
                // path must be a directory) with a warning.
                tracing::warn!("configured plugin path must be a directory: {resolved}");
                continue;
            }
            if is_absolute {
                apply_add(
                    &mut ops,
                    resolved.clone(),
                    json!({"type": "local", "path": resolved}),
                    spec_options,
                );
            } else {
                apply_add(
                    &mut ops,
                    resolved.clone(),
                    json!({"type": "package", "target": resolved}),
                    spec_options,
                );
            }
        }
    }

    // Unregister/cleanup generations no longer enabled (config
    // `-target` or removal): their tools must stop dispatching.
    let active_keys: std::collections::HashSet<String> = ops
        .iter()
        .filter(|(_, _, enabled, _)| *enabled)
        .filter(|(_, source, _, _)| source["type"] == "local")
        .filter_map(|(_, source, _, _)| source["path"].as_str().map(str::to_string))
        .collect();
    stark_js_host::retain_loaded(&active_keys, &harness);
    let mut seen_ids: std::collections::HashSet<String> = [
        stark_core::plugins::HOME_MEMORY_PLUGIN_ID,
        stark_core::plugins::GOAL_PLUGIN_ID,
    ]
    .iter()
    .map(|id| id.to_string())
    .collect();
    ops.into_iter()
        .filter(|(_, _, enabled, _)| *enabled)
        .map(|(_, source, _, options)| {
            if source["type"] != "local" {
                return discovered_plugin_failed(source, PLUGIN_PACKAGE_UNSUPPORTED_ERROR);
            }
            let path = source["path"].as_str().unwrap_or_default().to_string();
            let source_path = std::path::Path::new(&path);
            let Some(entrypoint) = stark_js_host::resolve_server_entrypoint(source_path) else {
                // GUI-only plugin (upstream loads it active with its
                // package id and no server part).
                let manifest = source_path.join("plugin.toml");
                if source_path.is_dir() && manifest.is_file() {
                    let id = stark_js_host::package_id_for_dir(source_path);
                    if let Some(bundle) =
                        stark_js_host::make_gui_bundle(source_path, &manifest, &id, &options, &[])
                    {
                        if !seen_ids.insert(id.clone()) {
                            return discovered_plugin_failed(
                                source,
                                &format!("Duplicate plugin ID: {id}"),
                            );
                        }
                        return json!({
                            "id": id,
                            "source": source,
                            "features": stark_js_host::entrypoint_features(
                                source_path,
                                Some(&bundle),
                                false,
                            ),
                            "state": {"status": "active"},
                        });
                    }
                }
                return discovered_plugin_failed(
                    source,
                    &format!("Plugin entrypoint not found: {path}"),
                );
            };
            let directory = entrypoint
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| source_path.to_path_buf());
            let target = stark_js_host::LocalTarget {
                source_key: path.clone(),
                entrypoint,
                directory,
                location_directory: harness.to_string_lossy().to_string(),
                options,
                storage_dir: harness.join(".deep_agents").join("plugin-storage"),
            };
            match stark_js_host::load_cached(target) {
                Ok(loaded) => {
                    if !seen_ids.insert(loaded.id.clone()) {
                        return discovered_plugin_failed(
                            source,
                            &format!("Duplicate plugin ID: {}", loaded.id),
                        );
                    }
                    stark_js_host::activate(&loaded);
                    json!({
                        "id": loaded.id,
                        "source": source,
                        "features": stark_js_host::entrypoint_features(
                            source_path,
                            loaded.gui.as_ref(),
                            true,
                        ),
                        "state": {"status": "active"},
                    })
                }
                Err(error) => discovered_plugin_failed(source, &error),
            }
        })
        .collect()
}

fn plugin_package_targets(inventory: &[Value]) -> Vec<String> {
    inventory
        .iter()
        .filter_map(|plugin| {
            (plugin["source"]["type"] == "package")
                .then(|| plugin["source"]["target"].as_str().map(str::to_string))
                .flatten()
        })
        .collect()
}

/// `GET /api/plugin` (upstream `plugin.list`).
pub(crate) async fn plugin_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    plugin_envelope(&state, &query, Value::Array(inventory))
}

/// `GET /api/plugin/gui` (upstream `plugin.gui`): serves the GUI
/// bundle of an activated local plugin with a `plugin.toml`
/// manifest; anything else 404s with the upstream not-found shape.
pub(crate) async fn plugin_gui_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(id) = query.get("id") else {
        return bad_request("id is required".to_string()).into_response();
    };
    let (directory, project) = match plugin_location(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    // Loading the inventory activates local plugins (cached), so a
    // GUI bundle exists exactly when the plugin lists active.
    let harness = state.harness_root.clone();
    let _ = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness)).await;
    if let Some(bundle) = stark_js_host::lookup_gui_bundle(id) {
        return Json(json!({
            "location": {"directory": directory, "project": project},
            "data": {
                "directory": bundle.directory,
                "manifest": bundle.manifest,
                "revision": bundle.revision,
                "options": bundle.options,
            },
        }))
        .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "PluginNotFoundError",
            "pluginID": id,
            "message": format!("No active plugin with a ./gui-experimental manifest: {id}"),
        })),
    )
        .into_response()
}

/// `POST /api/plugin/check` (upstream `plugin.check`): a named
/// target must be a package in the current inventory (unknown
/// targets error); known targets return the inventory unchanged
/// (no registry client yet, so nothing is ever outdated).
pub(crate) async fn plugin_check_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    // Payload decode first (non-string target), then location
    // resolution, then the inventory check (upstream order).
    let target = match request.get("target") {
        None => None,
        Some(value) => match value.as_str() {
            Some(target) => Some(target.to_string()),
            None => return bad_request("target must be a string".to_string()).into_response(),
        },
    };
    let (directory, project) = match plugin_location(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    if let Some(target) = &target
        && !plugin_package_targets(&inventory).contains(target)
    {
        return invalid_request(
            format!("Plugin package is not in the current server inventory: {target}"),
            Some("target"),
        );
    }
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": Value::Array(inventory),
    }))
    .into_response()
}

/// `POST /api/plugin/update` (upstream `plugin.update`): payload
/// decode, then location resolution, then the unknown-target
/// check; known package targets fail aggregated as unavailable
/// (no updater exists yet); an empty target list is a no-op 204
/// once location resolves.
pub(crate) async fn plugin_update_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let Some(items) = request.get("targets").and_then(Value::as_array) else {
        return bad_request("targets must be an array".to_string()).into_response();
    };
    let mut targets: Vec<String> = Vec::new();
    for item in items {
        let Some(target) = item.as_str() else {
            return bad_request("targets must be an array of strings".to_string()).into_response();
        };
        targets.push(target.to_string());
    }
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    let known = plugin_package_targets(&inventory);
    let unknown: Vec<String> = targets
        .iter()
        .filter(|target| !known.contains(*target))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return invalid_request(
            format!(
                "Plugin packages are not in the current server inventory: {}",
                unknown.join(", ")
            ),
            Some("targets"),
        );
    }
    if !targets.is_empty() {
        let failures = targets
            .iter()
            .map(|target| format!("{target}: Plugin updates are not supported by this server"))
            .collect::<Vec<_>>()
            .join("; ");
        return service_unavailable(
            format!("Failed to update plugin packages: {failures}"),
            "plugin",
        );
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Upstream realtime engines (`packages/ai/src/experimental/
/// realtime.ts`): protocol id -> (engine provider, transports).
fn voice_engine(protocol: &str) -> Option<(&'static str, &'static [&'static str])> {
    match protocol {
        "openai-live" => Some(("openai", &["webrtc"])),
        "openai-realtime" => Some(("openai", &["webrtc", "websocket"])),
        "xai-realtime" => Some(("xai", &["websocket"])),
        "gemini-live" => Some(("google", &["websocket"])),
        _ => None,
    }
}

/// Voice model offers from provider config (upstream
/// `Voice.models`): custom realtime models configured via model
/// `settings.realtime` whose protocol names a known engine.
/// Transports default to the engine's and intersect with any
/// configured list (empty result drops the model); availability
/// needs an endpoint (engine provider match or settings.baseURL)
/// and a credential (auth none, settings.apiKey, or provider key).
/// Stark has no builtin realtime engines, so the list is exactly
/// the configured customs, available ones first.
fn voice_models(state: &ServerState) -> Vec<Value> {
    let file = state.config.providers();
    let mut available_custom: Vec<Value> = Vec::new();
    let mut unavailable_custom: Vec<Value> = Vec::new();
    for (provider_id, provider) in &file.providers {
        for (model_key, spec) in &provider.models {
            let Some(settings) = spec.settings.as_ref() else {
                continue;
            };
            let Some(realtime) = settings.get("realtime").filter(|value| value.is_object()) else {
                continue;
            };
            let Some(protocol) = realtime
                .get("protocol")
                .and_then(Value::as_str)
                .filter(|protocol| !protocol.is_empty())
            else {
                continue;
            };
            let Some((engine_provider, engine_transports)) = voice_engine(protocol) else {
                continue;
            };
            let configured: Vec<String> = realtime
                .get("transports")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let transports: Vec<String> = if configured.is_empty() {
                engine_transports
                    .iter()
                    .map(|kind| kind.to_string())
                    .collect()
            } else {
                configured
                    .into_iter()
                    .filter(|kind| engine_transports.contains(&kind.as_str()))
                    .collect()
            };
            if transports.is_empty() {
                continue;
            }
            let has_endpoint = provider_id == engine_provider
                || settings
                    .get("baseURL")
                    .and_then(Value::as_str)
                    .is_some_and(|url| !url.is_empty());
            let has_credential = realtime.get("auth").and_then(Value::as_str) == Some("none")
                || settings
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .is_some_and(|key| !key.is_empty())
                || !state.config.resolve_key(provider_id).is_empty();
            let available = has_endpoint && has_credential;
            let info = json!({
                "model": format!("{provider_id}/{model_key}"),
                "name": if spec.label.is_empty() { model_key.as_str() } else { spec.label.as_str() },
                "engine": protocol,
                "provider": provider_id,
                "transports": transports,
                "available": available,
            });
            if available {
                available_custom.push(info);
            } else {
                unavailable_custom.push(info);
            }
        }
    }
    available_custom.extend(unavailable_custom);
    available_custom
}

/// `GET /api/experimental/voice/models` (upstream `voice.models`).
pub(crate) async fn voice_models_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    let models = voice_models(&state);
    let default = models
        .iter()
        .find(|model| model["available"] == true)
        .and_then(|model| model["model"].as_str().map(str::to_string));
    let mut data = json!({"models": models});
    if let Some(default) = default {
        data["default"] = json!(default);
    }
    Json(json!({"data": data})).into_response()
}

/// `POST /api/experimental/voice/session` (upstream
/// `voice.session`): validates against the offered models, then
/// fails unavailable — Stark has no realtime engine clients to
/// broker a WebRTC/WebSocket session with.
pub(crate) async fn voice_session_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let Some(model) = request.get("model").and_then(Value::as_str) else {
        return bad_request("model must be a string".to_string()).into_response();
    };
    let Some(transport) = request.get("transport").and_then(Value::as_object) else {
        return bad_request("transport is required".to_string()).into_response();
    };
    let transport_type = transport
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(transport_type, "webrtc" | "websocket") {
        return bad_request("transport type must be webrtc or websocket".to_string())
            .into_response();
    }
    if transport_type == "webrtc" && transport.get("sdp").and_then(Value::as_str).is_none() {
        return bad_request("sdp is required for webrtc transport".to_string()).into_response();
    }
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    let models = voice_models(&state);
    let Some(offer) = models.iter().find(|item| item["model"] == model) else {
        let listed = models
            .iter()
            .filter_map(|item| item["model"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let listed = if listed.is_empty() {
            "none".to_string()
        } else {
            listed
        };
        return invalid_request(
            format!("Unsupported voice model: {model}. This server lists {listed}."),
            None,
        );
    };
    let transports: Vec<String> = offer["transports"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !transports.iter().any(|kind| kind == transport_type) {
        return invalid_request(
            format!("{model} only supports {} transport", transports.join(", ")),
            None,
        );
    }
    let provider = offer["provider"].as_str().unwrap_or_default();
    service_unavailable(
        "Voice realtime sessions are not supported by this server".to_string(),
        provider,
    )
}

fn permission_not_found(request_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "PermissionNotFoundError",
            "requestID": request_id,
            "message": format!("Permission request not found: {request_id}"),
        })),
    )
        .into_response()
}

fn session_not_found(session_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "SessionNotFoundError",
            "sessionID": session_id,
            "message": format!("Session not found: {session_id}"),
        })),
    )
        .into_response()
}

fn conflict(resource: &str, message: String) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "_tag": "ConflictError",
            "message": message,
            "resource": resource,
        })),
    )
        .into_response()
}

fn saved_info(row: &stark_store::SavedPermission) -> Value {
    json!({
        "id": row.id,
        "projectID": row.project_id,
        "action": row.action,
        "resource": row.resource,
        "time": {"created": row.created_ms, "updated": row.updated_ms},
    })
}

pub(crate) fn location_project(state: &ServerState, directory: &str) -> Value {
    match state.registry.find_by_path(directory) {
        Some(record) => json!({
            "id": record.id,
            "directory": record.path,
            "canonical": record.path,
        }),
        None => {
            let id = stark_store::canonical_workspace_id(directory);
            json!({"id": id, "directory": directory, "canonical": directory})
        }
    }
}

/// `GET /api/permission/request` (upstream
/// `permission.request.list`): location envelope + pending list.
pub(crate) async fn permission_request_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = aliases::query_directory(&state, &query);
    if !std::path::Path::new(&directory).is_dir() {
        return location_not_found(&directory);
    }
    let project = location_project(&state, &directory);
    let requests: Vec<Value> = state
        .permissions
        .list()
        .await
        .iter()
        .map(stark_core::PermissionRequest::to_json)
        .collect();
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": requests,
    }))
    .into_response()
}

/// `GET /api/permission/saved` (upstream `permission.saved.list`).
pub(crate) async fn permission_saved_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Some(directory) = query.get("directory")
        && !std::path::Path::new(directory).is_dir()
    {
        return location_not_found(directory);
    }
    let project_id = query.get("projectID").cloned().unwrap_or_else(|| {
        let directory = aliases::query_directory(&state, &query);
        match state.registry.find_by_path(&directory) {
            Some(record) => record.id,
            None => stark_store::canonical_workspace_id(&directory),
        }
    });
    match state.store.permission_saved_list(Some(&project_id)).await {
        Ok(rows) => Json(json!({
            "data": rows.iter().map(saved_info).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// `PATCH /api/permission/saved/:id` (upstream
/// `permission.saved.update`).
pub(crate) async fn permission_saved_update_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let action = match request.get("action") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return crate::projects::invalid_request("action must be a string", "action"),
    };
    let resource = match request.get("resource") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return crate::projects::invalid_request("resource must be a string", "resource");
        }
    };
    match state
        .store
        .permission_saved_update(&id, action.as_deref(), resource.as_deref())
        .await
    {
        Ok(row) => Json(json!({"data": saved_info(&row)})).into_response(),
        Err(stark_store::StoreError::SavedPermissionNotFound(_)) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "PermissionSavedNotFoundError",
                "id": id,
                "message": format!("Saved permission not found: {id}"),
            })),
        )
            .into_response(),
        Err(stark_store::StoreError::SavedPermissionConflict { action, resource }) => conflict(
            &id,
            format!("A saved permission already allows {action} for {resource}"),
        ),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// `DELETE /api/permission/saved/:id` (upstream
/// `permission.saved.remove`): always 204.
pub(crate) async fn permission_saved_remove_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let _ = state.store.permission_saved_remove(&id).await;
    StatusCode::NO_CONTENT.into_response()
}

fn string_array(
    request: &Value,
    field: &str,
    required: bool,
) -> Result<Option<Vec<String>>, Box<Response>> {
    match request.get(field) {
        None => {
            if required {
                Err(Box::new(crate::projects::invalid_request(
                    &format!("{field} is required"),
                    field,
                )))
            } else {
                Ok(None)
            }
        }
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(Box::new(crate::projects::invalid_request(
                    &format!("{field} must contain at most 64 items"),
                    field,
                )));
            }
            let mut values = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(text) if text.len() <= 4096 => values.push(text.to_string()),
                    Some(_) => {
                        return Err(Box::new(crate::projects::invalid_request(
                            &format!("{field} items must be at most 4096 characters"),
                            field,
                        )));
                    }
                    None => {
                        return Err(Box::new(crate::projects::invalid_request(
                            &format!("{field} must contain only strings"),
                            field,
                        )));
                    }
                }
            }
            Ok(Some(values))
        }
        Some(_) => Err(Box::new(crate::projects::invalid_request(
            &format!("{field} must be an array"),
            field,
        ))),
    }
}

/// `POST /api/session/:sessionID/permission` (upstream
/// `session.permission.create`): evaluate and maybe ask.
pub(crate) async fn session_permission_create_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let Some(action) = request.get("action").and_then(Value::as_str) else {
        return crate::projects::invalid_request("action is required", "action");
    };
    let resources = match string_array(&request, "resources", true) {
        Ok(Some(values)) => values,
        Ok(None) => Vec::new(),
        Err(response) => return *response,
    };
    let save = match string_array(&request, "save", false) {
        Ok(values) => values,
        Err(response) => return *response,
    };
    let metadata = match request.get("metadata") {
        None => None,
        Some(value @ Value::Object(_)) => {
            if serde_json::to_string(value)
                .map(|text| text.len())
                .unwrap_or(usize::MAX)
                > 16384
            {
                return crate::projects::invalid_request(
                    "metadata must be at most 16384 bytes",
                    "metadata",
                );
            }
            // `required` is service-set only (upstream managed-ask
            // path); never honor a client-supplied flag.
            let mut value = value.clone();
            if let Some(object) = value.as_object_mut() {
                let _ = object.remove("required");
            }
            Some(value)
        }
        Some(_) => {
            return crate::projects::invalid_request("metadata must be an object", "metadata");
        }
    };
    let source = match request.get("source") {
        None => None,
        Some(value @ Value::Object(_)) => {
            let valid = value.get("type").and_then(Value::as_str) == Some("tool")
                && value.get("messageID").and_then(Value::as_str).is_some()
                && value.get("id").and_then(Value::as_str).is_some();
            if !valid {
                return crate::projects::invalid_request(
                    "source must be a tool source with messageID and id",
                    "source",
                );
            }
            Some(value.clone())
        }
        Some(_) => return crate::projects::invalid_request("source must be an object", "source"),
    };
    let agent = match request.get("agent") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return crate::projects::invalid_request("agent must be a string", "agent"),
    };
    let id = match request.get("id") {
        None => None,
        Some(Value::String(text)) if text.starts_with("per") => Some(text.clone()),
        Some(Value::String(_)) => {
            return crate::projects::invalid_request("id must start with per", "id");
        }
        Some(_) => return crate::projects::invalid_request("id must be a string", "id"),
    };
    let input = PermissionAskInput {
        id,
        session_id: session_id.clone(),
        agent,
        action: action.to_string(),
        resources,
        save,
        metadata,
        source,
        unattended: None,
    };
    let result = state.permissions.ask(input).await;
    match result {
        Ok(asked) => Json(json!({
            "data": {"id": asked.id, "effect": asked.effect}
        }))
        .into_response(),
        Err(stark_tools::PermissionAskError::SessionNotFound) => session_not_found(&session_id),
        Err(stark_tools::PermissionAskError::AlreadyExists(id)) => {
            conflict(&id, format!("Permission request already pending: {id}"))
        }
        Err(stark_tools::PermissionAskError::Internal(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(error) => bad_request(format!("{error:?}")).into_response(),
    }
}

/// `GET /api/session/:sessionID/permission` (upstream
/// `session.permission.list`).
pub(crate) async fn session_permission_list_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    let requests: Vec<Value> = state
        .permissions
        .for_session(&session_id)
        .await
        .iter()
        .map(stark_core::PermissionRequest::to_json)
        .collect();
    Json(json!({"data": requests})).into_response()
}

async fn owned_request(
    state: &ServerState,
    session_id: &str,
    request_id: &str,
) -> Result<stark_core::PermissionRequest, Box<Response>> {
    match state.permissions.get(request_id).await {
        Some(request) if request.session_id == session_id => Ok(request),
        _ => Err(Box::new(permission_not_found(request_id))),
    }
}

/// `GET /api/session/:sessionID/permission/:requestID`.
pub(crate) async fn session_permission_get_handler(
    State(state): State<ServerState>,
    Path((session_id, request_id)): Path<(String, String)>,
) -> Response {
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    match owned_request(&state, &session_id, &request_id).await {
        Ok(request) => Json(json!({"data": request.to_json()})).into_response(),
        Err(response) => *response,
    }
}

/// `POST /api/session/:sessionID/permission/:requestID/reply`.
pub(crate) async fn session_permission_reply_handler(
    State(state): State<ServerState>,
    Path((session_id, request_id)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    // Payload decode precedes handler checks (upstream order).
    let Some(decision) = request.get("decision").and_then(Value::as_str) else {
        return crate::projects::invalid_request("decision is required", "decision");
    };
    if !matches!(decision, "once" | "always" | "reject") {
        return crate::projects::invalid_request(
            "decision must be once, always, or reject",
            "decision",
        );
    }
    let message = match request.get("message") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return crate::projects::invalid_request("message must be a string", "message");
        }
    };
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    if owned_request(&state, &session_id, &request_id)
        .await
        .is_err()
    {
        return permission_not_found(&request_id);
    }
    match state
        .permissions
        .reply(&request_id, decision, message.as_deref())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(stark_tools::PermissionAskError::NotFound) => permission_not_found(&request_id),
        Err(stark_tools::PermissionAskError::Internal(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(error) => bad_request(format!("{error:?}")).into_response(),
    }
}
