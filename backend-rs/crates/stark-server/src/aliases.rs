//! Canonical location-scoped read aliases — ports of upstream
//! `packages/protocol/src/groups/{location,agent,model,provider,
//! config,flag,command,skill,server}.ts` read surfaces over Stark's
//! registries. (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/protocol/src/groups/*.ts):
//! - Stark's `{data}` envelope replaces upstream `Location.response`
//!   (`{location, data}`) everywhere, matching the rest of Stark.
//! - `GET /api/provider` keeps Stark's divergent UI payload (the
//!   canonical single-provider read is `GET /api/provider/:id`).
//! - Agent `mode` is derived from Stark visibility/delegation flags
//!   and `permissions` is empty (Stark enforces agent tool scopes in
//!   its own catalog, not rulesets).

use super::*;

use axum::extract::RawQuery;
use std::collections::HashSet;

pub(crate) fn query_directory(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
) -> String {
    // Upstream location query is a deepObject (`location[directory]=…`).
    // Keep accepting the legacy flat `directory` parameter for Stark clients.
    query
        .get("location[directory]")
        .or_else(|| query.get("directory"))
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.harness_root.to_string_lossy().to_string())
}

/// The `Location.PublicRef` half of upstream's `Location.response` envelope.
pub(crate) fn location_ref_value(state: &ServerState, directory: &str) -> Value {
    let _ = state;
    json!({ "directory": directory })
}

/// Upstream `Location.response`: every location-scoped success body is
/// `{ location: { directory }, data }`.
pub(crate) fn location_json(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
    data: Value,
) -> Response {
    let directory = query_directory(state, query);
    Json(json!({
        "location": location_ref_value(state, &directory),
        "data": data,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Location

/// `POST /api/experimental/location/scratch` (upstream
/// `location.scratch`): creates a persistent scratch directory under the
/// global data root for sessions started without a project. Behind the
/// `no_project` flag (403 ForbiddenError while off).
pub(crate) async fn location_scratch_handler(State(state): State<ServerState>) -> Response {
    if !stark_config::flags::enabled("no_project") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"_tag": "ForbiddenError", "message": "No project is disabled"})),
        )
            .into_response();
    }
    let directory = state
        .harness_root
        .join("scratch")
        .join(uuid::Uuid::new_v4().to_string());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(&directory) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "_tag": "ServiceUnavailableError",
                "message": error.to_string(),
                "service": "location",
            })),
        )
            .into_response();
    }
    let resolved = std::path::absolute(&directory).unwrap_or(directory);
    Json(json!({"directory": resolved.to_string_lossy()})).into_response()
}

pub(crate) async fn location_get_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    let canonical = std::fs::canonicalize(&directory)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| directory.clone());
    let project = if let Some(id) = state.registry.scratch_project_id(&directory) {
        let resolved = match state.registry.ensure_scratch_project(&directory) {
            Ok(Some(record)) => record.path,
            Ok(None) => directory.clone(),
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "_tag": "UnknownError",
                        "message": format!("failed to resolve scratch project: {error}"),
                    })),
                )
                    .into_response();
            }
        };
        json!({
            "id": id,
            "directory": resolved,
            "canonical": resolved,
        })
    } else {
        json!({
            "id": stark_store::canonical_workspace_id(&directory),
            "directory": directory,
            "canonical": canonical,
        })
    };
    // Upstream `location.get` returns `Location.PublicInfo` directly:
    // `{ directory, project }`.
    Json(json!({
        "directory": directory,
        "project": project,
    }))
    .into_response()
}

/// Cancels pending permissions/forms/questions and notifies clients
/// that this location's cached services were shut down (upstream
/// `LocationLifecycle.shutdown`). Stark has one process-global
/// location, so every pending interaction is settled. Divergence:
/// cancelled interactions surface as cancelled/aborted tool outcomes
/// rather than upstream's step-boundary interruption.
async fn shutdown_location_interactions(state: &ServerState) {
    state.permissions.cancel_pending().await;
    state.forms.cancel_pending().await;
    state.questions.cancel_pending();
    state
        .event_feed
        .publish(&ServerEvent::new("location.shutdown", json!({})));
}

pub(crate) async fn location_reload_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let _directory = query_directory(&state, &query);
    state.config.reload();
    shutdown_location_interactions(&state).await;
    StatusCode::NO_CONTENT.into_response()
}

// ---------------------------------------------------------------------------
// Agents

fn agent_mode(agent: &stark_config::EffectiveAgent) -> &'static str {
    if !agent.ui_visible {
        "subagent"
    } else if agent.delegatable {
        "all"
    } else {
        "primary"
    }
}

pub(crate) fn agent_info(agent: &stark_config::EffectiveAgent) -> Value {
    let mut info = json!({
        "id": agent.key,
        "name": agent.display,
        "model": {"providerID": agent.provider, "id": agent.model},
        "request": {},
        "mode": agent_mode(agent),
        "hidden": !agent.ui_visible,
        "permissions": [],
    });
    if let Some(system) = &agent.system_prompt
        && !system.is_empty()
    {
        info["system"] = json!(system);
    }
    if let Some(persona) = &agent.persona
        && !persona.is_empty()
    {
        info["instructions"] = json!(persona);
    }
    if !agent.description.is_empty() {
        info["description"] = json!(agent.description);
    }
    if let Some(steps) = agent.steps {
        info["steps"] = json!(steps);
    }
    info
}

pub(crate) async fn agent_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let registry = agent_registry(&state);
    let data = Value::Array(registry.list().iter().map(agent_info).collect());
    location_json(&state, &query, data)
}

pub(crate) async fn agent_get_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let registry = agent_registry(&state);
    match registry.get(&agent_id) {
        Some(agent) => location_json(&state, &query, agent_info(agent)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "AgentNotFoundError",
                "agentID": agent_id,
                "message": format!("Agent not found: {agent_id}"),
            })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Models / providers

pub(crate) fn model_info(provider_id: &str, model: &stark_config::ModelSummary) -> Value {
    json!({
        "id": model.id,
        "modelID": model.id,
        "providerID": provider_id,
        "type": "chat",
        "name": model.label,
        "capabilities": {
            "tools": true,
            "freeform": model.freeform,
            "input": ["text", "image"],
            "output": ["text"],
            "temperature": !model.reasoning,
        },
        "variants": [],
        "time": {"released": 0},
        "cost": [],
        "status": "active",
        "enabled": true,
        "limit": {
            "context": model.context.unwrap_or(0),
            "output": 0,
        },
    })
}

const MODEL_TYPES: &[&str] = &[
    "chat",
    "decision",
    "image",
    "video",
    "realtime",
    "embedding",
    "transcription",
    "speech",
];

fn parse_types(raw: &Option<String>, types: &mut Vec<String>) {
    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            if key == "types" && !value.is_empty() {
                types.push(value.into_owned());
            }
        }
    }
}

pub(crate) async fn model_list_handler(
    State(state): State<ServerState>,
    RawQuery(raw): RawQuery,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mut types: Vec<String> = Vec::new();
    parse_types(&raw, &mut types);
    for kind in &types {
        if !MODEL_TYPES.contains(&kind.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "_tag": "InvalidRequestError",
                    "message": format!("invalid model type: {kind}"),
                    "field": "types",
                })),
            )
                .into_response();
        }
    }
    let wanted: HashSet<&str> = if types.is_empty() {
        HashSet::from(["chat"])
    } else {
        types.iter().map(String::as_str).collect()
    };
    if !wanted.contains("chat") {
        return location_json(&state, &query, json!([]));
    }
    let mut models = Vec::new();
    for provider in state.config.provider_summaries() {
        for model in &provider.models {
            models.push(model_info(&provider.id, model));
        }
    }
    location_json(&state, &query, Value::Array(models))
}

pub(crate) async fn model_default_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let summaries = state.config.provider_summaries();
    let active = state.config.active_provider();
    let found = summaries
        .iter()
        .find(|p| p.id == active)
        .and_then(|provider| {
            provider
                .models
                .iter()
                .find(|model| {
                    model.id == provider.default_model || model.key == provider.default_model
                })
                .map(|model| model_info(&provider.id, model))
        });
    location_json(&state, &query, found.unwrap_or(Value::Null))
}

pub(crate) async fn provider_get_handler(
    State(state): State<ServerState>,
    Path(provider_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    match state
        .config
        .provider_summaries()
        .into_iter()
        .find(|provider| provider.id.eq_ignore_ascii_case(&provider_id))
    {
        Some(provider) => location_json(
            &state,
            &query,
            json!({
                "id": provider.id,
                "name": provider.label,
                "activation": "auto",
                "package": "",
            }),
        ),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "ProviderNotFoundError",
                "providerID": provider_id,
                "message": format!("Provider not found: {provider_id}"),
            })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Config / flags / shells

fn config_entries(state: &ServerState, directory: &str) -> Vec<Value> {
    let workspace = PathBuf::from(directory);
    stark_config::document::load_documents(&state.harness_root, Some(&workspace))
        .into_iter()
        .map(|entry| {
            let mut out = json!({"type": "document", "info": entry.value});
            if std::path::Path::new(&entry.source).is_file() {
                out["path"] = json!(entry.source);
            }
            out
        })
        .collect()
}

pub(crate) async fn config_get_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    Json(json!(config_entries(&state, &directory))).into_response()
}

fn set_or_delete(object: &mut serde_json::Map<String, Value>, key: &str, value: &Value) {
    match value {
        Value::Null => {
            object.remove(key);
        }
        other => {
            object.insert(key.to_string(), other.clone());
        }
    }
}

/// `PATCH /api/experimental/config` (upstream `config.update`):
/// applies shell/agents/experimental patches to the global config
/// document and reloads.
pub(crate) async fn config_update_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    if !request.is_object() {
        return bad_request("config patch must be an object".to_string()).into_response();
    }
    let dir = state.harness_root.join(".deep_agents").join("config");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return bad_request(error.to_string()).into_response();
    }
    let path = dir.join("opencode.json");
    let mut current: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    let Some(current_map) = current.as_object_mut() else {
        return bad_request("global config document is not an object".to_string()).into_response();
    };
    if let Some(shell) = request.get("shell") {
        if !shell.is_null() && !shell.is_string() {
            return bad_request("shell must be a string or null".to_string()).into_response();
        }
        set_or_delete(current_map, "shell", shell);
    }
    if let Some(agents) = request.get("agents") {
        let Some(agents) = agents.as_object() else {
            return bad_request("agents must be an object".to_string()).into_response();
        };
        for (id, patch) in agents {
            let Some(patch) = patch.as_object() else {
                return bad_request(format!("agents.{id} must be an object")).into_response();
            };
            if let Some(model) = patch.get("model") {
                let entry = current_map
                    .entry("agents".to_string())
                    .or_insert_with(|| json!({}));
                if !entry.is_object() {
                    *entry = json!({});
                }
                let agent_entry = entry
                    .as_object_mut()
                    .expect("agents object")
                    .entry(id.clone())
                    .or_insert_with(|| json!({}));
                if !agent_entry.is_object() {
                    *agent_entry = json!({});
                }
                set_or_delete(
                    agent_entry.as_object_mut().expect("agent object"),
                    "model",
                    model,
                );
            }
        }
    }
    if let Some(experimental) = request.get("experimental") {
        let Some(experimental) = experimental.as_object() else {
            return bad_request("experimental must be an object".to_string()).into_response();
        };
        for key in ["mcp_apps", "env_secrets"] {
            if let Some(value) = experimental.get(key) {
                if !value.is_null() && !value.is_boolean() {
                    return bad_request(format!("experimental.{key} must be a boolean or null"))
                        .into_response();
                }
                let entry = current_map
                    .entry("experimental".to_string())
                    .or_insert_with(|| json!({}));
                if !entry.is_object() {
                    *entry = json!({});
                }
                set_or_delete(
                    entry.as_object_mut().expect("experimental object"),
                    key,
                    value,
                );
            }
        }
    }
    let text = match serde_json::to_string_pretty(&current) {
        Ok(text) => text,
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    if let Err(error) = std::fs::write(&path, text) {
        return bad_request(error.to_string()).into_response();
    }
    state.config.reload();
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn config_shells_handler(State(_state): State<ServerState>) -> Response {
    let shells: Vec<Value> = stark_tools::shell_select::list()
        .into_iter()
        .map(|shell| {
            json!({
                "path": shell.path,
                "name": shell.name,
                "acceptable": shell.acceptable,
            })
        })
        .collect();
    Json(json!(shells)).into_response()
}

pub(crate) async fn flag_get_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // Upstream FlagHandler reports only `ConfigFlag.ui` flags (clients adapt
    // their UI from them), not the whole flag registry.
    let resolved = stark_config::flags::resolve_env();
    let mut out = serde_json::Map::new();
    for key in stark_config::flags::UI_FLAGS {
        let enabled = resolved.get(*key).is_some_and(|state| state.enabled);
        out.insert((*key).to_string(), json!(enabled));
    }
    location_json(&state, &query, Value::Object(out))
}

// ---------------------------------------------------------------------------
// Commands

fn command_sanitize(value: &str) -> String {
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
}

fn template_description(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_frontmatter = false;
    let mut seen_open = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if !seen_open && trimmed.starts_with("---") {
            seen_open = true;
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if trimmed.starts_with("---") {
                break;
            }
            if let Some(description) = trimmed.strip_prefix("description:") {
                let description = description.trim().trim_matches('"').trim_matches('\'');
                if !description.is_empty() {
                    return Some(description.to_string());
                }
            }
        }
    }
    None
}

pub(crate) async fn command_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    let workspace = PathBuf::from(&directory);
    let mut commands: Vec<Value> = vec![
        json!({"name": "init", "description": "Initialize project instructions"}),
        json!({"name": "review", "description": "Review current changes"}),
        json!({"name": "automation", "description": "Create and manage automations"}),
        json!({"name": "goal", "description": "Set or view the session goal"}),
    ];
    let roots = [
        workspace.join(".opencode").join("commands"),
        workspace.join(".opencode").join("command"),
        state.harness_root.join(".deep_agents").join("commands"),
    ];
    let mut seen: HashSet<String> = commands
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    for root in &roots {
        let Ok(dir) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(name) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            let mut info = json!({"name": name});
            if let Some(description) = template_description(&path) {
                info["description"] = json!(description);
            }
            commands.push(info);
        }
    }
    if let Some(manager) = stark_tools::McpManager::global() {
        for entry in manager.prompt_definitions() {
            let server = entry.get("server").and_then(Value::as_str).unwrap_or("");
            let prompt = entry.get("name").and_then(Value::as_str).unwrap_or("");
            if server.is_empty() || prompt.is_empty() {
                continue;
            }
            let name = format!("{}:{}", command_sanitize(server), command_sanitize(prompt));
            if !seen.insert(name.clone()) {
                continue;
            }
            let mut info = json!({"name": name});
            if let Some(description) = entry.get("description").and_then(Value::as_str)
                && !description.is_empty()
            {
                info["description"] = json!(description);
            }
            commands.push(info);
        }
    }
    commands.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });
    location_json(&state, &query, Value::Array(commands))
}

// ---------------------------------------------------------------------------
// Skills

fn skill_roots(workspace: &std::path::Path, harness_root: &std::path::Path) -> Vec<PathBuf> {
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
    workspace: &std::path::Path,
    harness_root: &std::path::Path,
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
                .is_some_and(|n| n.eq_ignore_ascii_case(skill_id))
            {
                return Some((path, text));
            }
        }
    }
    None
}

pub(crate) async fn skill_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    let workspace = PathBuf::from(&directory);
    let entries = stark_tools::catalog_entries(&workspace, &state.harness_root, None).await;
    let mut out = Vec::new();
    for entry in entries {
        let (path, content) = match find_skill_file(&workspace, &state.harness_root, &entry.name) {
            Some((path, text)) => (
                path.to_string_lossy().replace('\\', "/"),
                strip_frontmatter(&text).trim().to_string(),
            ),
            None => (entry.source.clone(), String::new()),
        };
        let mut info = json!({
            "id": entry.name,
            "name": entry.name,
            "path": path,
            "content": content,
        });
        if !entry.description.is_empty() {
            info["description"] = json!(entry.description);
        }
        out.push(info);
    }
    location_json(&state, &query, Value::Array(out))
}

pub(crate) async fn skill_file_handler(
    State(state): State<ServerState>,
    Path((skill_id, file)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    let workspace = PathBuf::from(&directory);
    let Some((skill_md, _)) = find_skill_file(&workspace, &state.harness_root, &skill_id) else {
        return not_found(format!("skill not found: {skill_id}")).into_response();
    };
    let Some(skill_dir) = skill_md.parent().map(std::path::Path::to_path_buf) else {
        return not_found(format!("skill not found: {skill_id}")).into_response();
    };
    let root = std::fs::canonicalize(&skill_dir).unwrap_or(skill_dir);
    let target = root.join(&file);
    let Ok(canonical) = std::fs::canonicalize(&target) else {
        return not_found(format!("skill file not found: {file}")).into_response();
    };
    if !canonical.starts_with(&root) {
        return not_found(format!("skill file not found: {file}")).into_response();
    }
    let Ok(bytes) = std::fs::read(&canonical) else {
        return not_found(format!("skill file not found: {file}")).into_response();
    };
    let mime = stark_store::detect_media_type(&bytes)
        .map(str::to_string)
        .unwrap_or_else(|| {
            match canonical
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "md" => "text/markdown".to_string(),
                "txt" => "text/plain".to_string(),
                "json" => "application/json".to_string(),
                "ts" => "text/typescript".to_string(),
                "js" => "text/javascript".to_string(),
                "py" => "text/x-python".to_string(),
                _ => "application/octet-stream".to_string(),
            }
        });
    ([(axum::http::header::CONTENT_TYPE, mime)], bytes).into_response()
}

// ---------------------------------------------------------------------------
// Server info

// ---------------------------------------------------------------------------
// Server pairing (upstream ServerPairing + ServerAuth session tokens)

const PAIRING_TTL_SECS: i64 = 300;
const PAIRING_CAPACITY: usize = 1000;
const SESSION_COOKIE_SECONDS: i64 = 400 * 24 * 60 * 60;

fn pairing_codes() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static CODES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
        std::sync::OnceLock::new();
    CODES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn pairing_issue() -> String {
    use base64::Engine as _;
    let seed = format!("{}{}", Uuid::new_v4(), Uuid::new_v4());
    let code = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&seed.as_bytes()[..16]);
    let expiry = chrono::Utc::now().timestamp() + PAIRING_TTL_SECS;
    let mut codes = pairing_codes().lock().unwrap_or_else(|p| p.into_inner());
    if codes.len() >= PAIRING_CAPACITY {
        // Evict the soonest expiring (upstream Cache evicts LRU-ish;
        // codes are short-lived random strings).
        if let Some(oldest) = codes
            .iter()
            .min_by_key(|(_, expiry)| *expiry)
            .map(|(code, _)| code.clone())
        {
            codes.remove(&oldest);
        }
    }
    codes.insert(code.clone(), expiry);
    code
}

fn pairing_consume(code: &str) -> bool {
    let mut codes = pairing_codes().lock().unwrap_or_else(|p| p.into_inner());
    match codes.remove(code) {
        Some(expiry) => expiry > chrono::Utc::now().timestamp(),
        None => false,
    }
}

/// Upstream `ServerAuth.passwordOf`: env-configured password only in
/// Stark (no server password config surface); empty means unset.
pub(crate) fn server_password() -> Option<String> {
    std::env::var("OPENCODE_SERVER_PASSWORD")
        .or_else(|_| std::env::var("STARK_SERVER_PASSWORD"))
        .ok()
        .filter(|value| !value.is_empty())
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha2::Sha256::digest(key);
        block[..32].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend(block.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(message);
    let inner_hash = sha2::Sha256::digest(&inner);
    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend(block.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha2::Sha256::digest(&outer).to_vec()
}

fn sign_session(password: &str, payload: &str) -> String {
    use base64::Engine as _;
    let key = hmac_sha256(password.as_bytes(), b"opencode-session-v1");
    let mac = hmac_sha256(&key, payload.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac)
}

fn constant_time_bytes_equal(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

/// Upstream `ServerAuth.verifySession`: `<future-unix-seconds>.<urlsafe-hmac>`.
fn verify_session_token(password: &str, token: &str) -> bool {
    let Some((stamp, mac)) = token.split_once('.') else {
        return false;
    };
    if stamp.is_empty() || !stamp.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let expected = sign_session(password, stamp);
    constant_time_bytes_equal(expected.as_bytes(), mac.as_bytes())
}

/// Upstream `credentialFromRequest`: `auth_token` query (base64
/// `user:password`) wins over `Authorization: Basic ...`.
pub(crate) fn credential_from_request(
    headers: &axum::http::HeaderMap,
    query: Option<&str>,
) -> (String, String) {
    use base64::Engine as _;
    let mut encoded: Option<String> = None;
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "auth_token" && !value.is_empty() {
                encoded = Some(value.into_owned());
                break;
            }
        }
    }
    if encoded.is_none()
        && let Some(header) = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
    {
        let header = header.trim();
        if header.len() > 6 && header[..6].eq_ignore_ascii_case("basic ") {
            encoded = Some(header[6..].trim().to_string());
        }
    }
    let Some(encoded) = encoded else {
        return (String::new(), String::new());
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return (String::new(), String::new());
    };
    let Ok(text) = String::from_utf8(decoded) else {
        return (String::new(), String::new());
    };
    match text.split_once(':') {
        Some((user, password)) => (user.to_string(), password.to_string()),
        None => (String::new(), String::new()),
    }
}

/// Upstream `authorizedRequest`: Basic username must be `opencode`, and
/// the password must equal the configured server password or be a valid
/// signed session token. False when no server password is configured.
pub(crate) fn upstream_request_authorized(
    headers: &axum::http::HeaderMap,
    query: Option<&str>,
) -> bool {
    let Some(password) = server_password() else {
        return false;
    };
    let (user, supplied) = credential_from_request(headers, query);
    if user != "opencode" {
        return false;
    }
    constant_time_bytes_equal(supplied.as_bytes(), password.as_bytes())
        || verify_session_token(&password, &supplied)
}

fn issue_session_token(password: &str) -> String {
    let stamp = (chrono::Utc::now().timestamp() + SESSION_COOKIE_SECONDS).to_string();
    format!("{}.{}", stamp, sign_session(password, &stamp))
}

/// Managed-policy deny for `experimental.server.pair` (upstream
/// RemoteAccess over the base config location): returns the denial
/// message when a matching deny statement wins.
fn pair_denied(state: &ServerState) -> Option<String> {
    let entries =
        stark_config::document::load_documents(&state.harness_root, Some(&state.harness_root));
    let wildcard = |pattern: &str, value: &str| -> bool {
        if pattern == "*" {
            return true;
        }
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 1 {
            return pattern == value;
        }
        let mut rest = value;
        for (index, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            if index == 0 {
                if !rest.starts_with(part) {
                    return false;
                }
                rest = &rest[part.len()..];
            } else if index == parts.len() - 1 {
                return rest.ends_with(part);
            } else {
                match rest.find(part) {
                    Some(at) => rest = &rest[at + part.len()..],
                    None => return false,
                }
            }
        }
        true
    };
    // Earliest-loaded wins: scan documents in reverse load order and
    // take the last matching statement in each (upstream findLast
    // over reversed statement list).
    for entry in entries.iter().rev() {
        if let Some(policies) = entry.value.get("policies").and_then(Value::as_array) {
            for policy in policies.iter().rev() {
                if policy.get("action").and_then(Value::as_str) == Some("experimental.server.pair")
                    && policy
                        .get("resource")
                        .and_then(Value::as_str)
                        .is_some_and(|pattern| wildcard(pattern, "*"))
                    && policy.get("effect").and_then(Value::as_str) == Some("deny")
                {
                    return Some(
                        "Blocked by configuration policy: remote access is turned off".to_string(),
                    );
                }
            }
        }
    }
    None
}

pub(crate) async fn server_pair_handler(State(state): State<ServerState>) -> Response {
    if let Some(message) = pair_denied(&state) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"_tag": "ForbiddenError", "message": message})),
        )
            .into_response();
    }
    let code = pairing_issue();
    Json(json!({"code": code, "expires_in": PAIRING_TTL_SECS})).into_response()
}

pub(crate) async fn server_connect_handler(
    State(state): State<ServerState>,
    Path(code): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(message) = pair_denied(&state) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"_tag": "ForbiddenError", "message": message})),
        )
            .into_response();
    }
    let browser = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));
    // Upstream: browser navigations redirect to the web app with
    // the pairing code in the URL fragment, without consuming it
    // or setting a cookie; JSON clients redeem via the token.
    if browser {
        let encoded = code
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect::<String>();
        return (
            StatusCode::FOUND,
            [
                (axum::http::header::LOCATION, format!("/#pair={encoded}")),
                (axum::http::header::CACHE_CONTROL, "no-store".to_string()),
            ],
        )
            .into_response();
    }
    let consumed = pairing_consume(&code);
    let token = match (&consumed, server_password()) {
        (true, Some(password)) => Some(issue_session_token(&password)),
        _ => None,
    };
    let Some(token) = token else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "_tag": "UnauthorizedError",
                "message": "Pairing link expired or already used",
            })),
        )
            .into_response();
    };
    Json(json!({"token": token})).into_response()
}

// ---------------------------------------------------------------------------
// Debug + migration status

#[cfg(windows)]
fn process_rss_bytes() -> u64 {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        )
    };
    if ok != 0 {
        counters.working_set_size as u64
    } else {
        0
    }
}

#[cfg(not(windows))]
fn process_rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")
                    .and_then(|value| {
                        value
                            .trim()
                            .trim_end_matches(" kB")
                            .trim()
                            .parse::<u64>()
                            .ok()
                    })
                    .map(|kb| kb * 1024)
            })
        })
        .unwrap_or(0)
}

/// `POST /api/debug/heap-dump` — DIVERGES FROM vendor/opencode
/// (handlers/debug.ts): there is no JS heap to snapshot in the Rust
/// server; writes a JSON process-memory dump to the same-shaped
/// path and reports Node-shaped memory fields (only `rss` real).
pub(crate) async fn debug_heap_dump_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = PathBuf::from(query_directory(&state, &query));
    // The upstream default is the server log directory; Stark has no
    // dedicated log dir, so the harness root is the default base.
    let dir = if query.contains_key("directory") {
        directory
    } else {
        state.harness_root.clone()
    };
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return bad_request(error.to_string()).into_response();
    }
    let rss = process_rss_bytes();
    let stamp = chrono::Utc::now().timestamp_millis();
    let path = dir.join(format!("stark-heap-{stamp}.heapsnapshot"));
    let dump = json!({
        "pid": std::process::id(),
        "rss": rss,
        "note": "Stark has no JS heap snapshot; this file contains process memory counters.",
    });
    if let Err(error) = std::fs::write(
        &path,
        serde_json::to_string_pretty(&dump).unwrap_or_default(),
    ) {
        return bad_request(error.to_string()).into_response();
    }
    Json(json!({
        "path": path.to_string_lossy().replace('\\', "/"),
        "pid": std::process::id(),
        "memory": {
            "rss": rss,
            "heapTotal": 0,
            "heapUsed": 0,
            "external": 0,
            "arrayBuffers": 0,
        },
    }))
    .into_response()
}

/// `GET /api/debug/location` — loaded locations are Stark's
/// registered workspaces.
pub(crate) async fn debug_location_list_handler(State(state): State<ServerState>) -> Response {
    let locations: Vec<Value> = state
        .registry
        .list()
        .into_iter()
        .map(|record| json!({"directory": record.path}))
        .collect();
    Json(json!(locations)).into_response()
}

/// `DELETE /api/debug/location?directory=` — evicting a location
/// reloads config, cancels its pending interactions with
/// `location.shutdown`, and drops the agent-registry cache so its
/// next use boots fresh (Stark services are process-global).
pub(crate) async fn debug_location_evict_handler(
    State(state): State<ServerState>,
    Query(_query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.config.reload();
    if let Ok(mut cache) = state.registry_cache.lock() {
        *cache = None;
    }
    shutdown_location_interactions(&state).await;
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/experimental/migration/v1` — Stark's session store is
/// native (no V1→V2 migration exists to run), so the status is
/// always completed. Stark's own legacy-import surface stays at
/// `/api/migration/*`.
pub(crate) async fn migration_v1_status_handler(State(_state): State<ServerState>) -> Response {
    Json(json!({"status": "completed"})).into_response()
}

/// `GET /api/reference` (upstream `reference.list`): public infos
/// (description/hidden stripped from the source, kept on the info).
pub(crate) async fn reference_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query_directory(&state, &query);
    let workspace = PathBuf::from(&directory);
    let documents: Vec<(String, Value)> =
        stark_config::document::load_documents(&state.harness_root, Some(&workspace))
            .into_iter()
            .map(|entry| (entry.source, entry.value))
            .collect();
    let references =
        stark_core::references::list_references(&documents, &workspace, &state.harness_root);
    let out: Vec<Value> = references
        .iter()
        .map(|reference| {
            use stark_core::references::ReferenceSource;
            let source = match &reference.source {
                ReferenceSource::Local { path, .. } => {
                    json!({"type": "local", "path": path})
                }
                ReferenceSource::Git {
                    repository, branch, ..
                } => {
                    let mut source = json!({"type": "git", "repository": repository});
                    if let Some(branch) = branch {
                        source["branch"] = json!(branch);
                    }
                    source
                }
            };
            let mut info = json!({
                "name": reference.name,
                "path": reference.path,
                "source": source,
            });
            if let Some(description) = &reference.description {
                info["description"] = json!(description);
            }
            if let Some(hidden) = reference.hidden {
                info["hidden"] = json!(hidden);
            }
            info
        })
        .collect();
    location_json(&state, &query, Value::Array(out))
}

pub(crate) async fn server_info_handler(State(_state): State<ServerState>) -> Response {
    let host = std::env::var("STARK_HOST")
        .or_else(|_| std::env::var("STARK_BIND"))
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("STARK_PORT").unwrap_or_else(|_| "8124".to_string());
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|value| !value.is_empty());
    let mut info = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "urls": [format!("http://{host}:{port}")],
        "paths": {"tmp": std::env::temp_dir().to_string_lossy().replace('\\', "/")},
        "capabilities": {"persistentPty": true},
    });
    if let Some(hostname) = hostname {
        info["hostname"] = json!(hostname);
    }
    Json(info).into_response()
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn session_tokens_match_upstream_signature_shape() {
        let password = "secret-pass";
        let token = issue_session_token(password);
        assert!(verify_session_token(password, &token));
        assert!(!verify_session_token("other-pass", &token));
        assert!(!verify_session_token(password, "not-a-token"));
        assert!(!verify_session_token(password, "abc.deadbeef"));
        // Future expiry format is `<seconds>.<urlsafe-mac>`.
        let (stamp, mac) = token.split_once('.').expect("dot");
        assert!(stamp.chars().all(|c| c.is_ascii_digit()));
        assert!(!mac.contains('=') && !mac.contains('+') && !mac.contains('/'));
    }

    #[test]
    fn basic_and_auth_token_credentials_decode_like_upstream() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode("opencode:pw");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Basic {encoded}").parse().unwrap(),
        );
        assert_eq!(
            credential_from_request(&headers, None),
            ("opencode".to_string(), "pw".to_string())
        );
        let empty = axum::http::HeaderMap::new();
        let query = format!("auth_token={encoded}");
        assert_eq!(
            credential_from_request(&empty, Some(&query)),
            ("opencode".to_string(), "pw".to_string())
        );
        // auth_token wins over a conflicting header, as upstream.
        let mut conflicting = headers.clone();
        conflicting.insert(
            axum::http::header::AUTHORIZATION,
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("opencode:other")
            )
            .parse()
            .unwrap(),
        );
        assert_eq!(
            credential_from_request(&conflicting, Some(&query)),
            ("opencode".to_string(), "pw".to_string())
        );
    }
}
