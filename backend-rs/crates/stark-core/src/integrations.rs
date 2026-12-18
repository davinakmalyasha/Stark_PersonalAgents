//! Integrations + credentials + well-known sources — ports of
//! upstream `packages/core/src/integration.ts`,
//! `credential.ts`, and `wellknown.ts` serving the protocol groups
//! in `packages/protocol/src/groups/{integration,credential}.ts`.
//!
//! Registered integrations today:
//! - every remote MCP server without `oauth: false` (upstream
//!   `mcp/index.ts` `register()`), id `mcp_<sha1(name\0url)[:16]>`
//!   with one OAuth method;
//! - well-known sources with a manifest `auth` command, id = origin,
//!   with one `login` command method.
//!
//! Provider integrations (Console/Go sign-in) land with the Console
//! stack. Connection attempts exist: MCP OAuth attempts live in
//! `stark-tools` (loopback/paste-code), well-known command attempts
//! below (stdout → key credential); this module owns discovery +
//! credential storage + the key/external connect paths.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use stark_store::{ChatStore, CredentialRecord};

// ---------------------------------------------------------------------------
// Credential entries

pub fn new_credential_id() -> String {
    // Upstream ids are `cred_` + ascending Crockford; timestamp +
    // random suffix keeps the same sortable-enough shape.
    let now = chrono::Utc::now().timestamp_millis();
    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
    format!("cred_{now:x}{rand:06x}")
}

pub fn credential_entry_json(record: &CredentialRecord) -> Value {
    json!({
        "id": record.id,
        "integrationID": record.integration_id,
        "label": record.label,
        "active": record.active,
        "value": record.value,
    })
}

pub async fn credential_list_json(store: &ChatStore) -> Vec<Value> {
    store
        .credential_list()
        .await
        .map(|records| records.iter().map(credential_entry_json).collect())
        .unwrap_or_default()
}

/// Connection list for one integration: one entry per credential,
/// with `needs_auth` status when an OAuth grant has expired.
/// Connection label: upstream `label(credential)` returns the org
/// name for Console oauth credentials.
fn connection_label(record: &CredentialRecord) -> String {
    if record.value.get("type").and_then(Value::as_str) == Some("oauth")
        && let Some(name) = record
            .value
            .get("metadata")
            .and_then(|metadata| metadata.get("orgName"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    record.label.clone()
}

fn connections_json(records: &[CredentialRecord]) -> Vec<Value> {
    let now = chrono::Utc::now().timestamp_millis();
    records
        .iter()
        .map(|record| {
            let method = record
                .value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("key");
            let mut entry = json!({
                "type": "credential",
                "id": record.id,
                "label": connection_label(record),
                "method": method,
            });
            if method == "oauth"
                && record
                    .value
                    .get("expires")
                    .and_then(Value::as_i64)
                    .is_some_and(|expires| expires <= now)
            {
                entry["status"] = json!({
                    "status": "needs_auth",
                    "message": "OAuth credential expired; sign in again.",
                });
            }
            entry
        })
        .collect()
}

// ---------------------------------------------------------------------------
// MCP integration registration

/// Upstream suffix: `"mcp_" + sha1(name + "\0" + url)[:16]`.
/// Lives in stark-tools (the MCP manager owns registration).
pub fn mcp_integration_id(name: &str, url: &str) -> String {
    stark_tools::mcp_integration_id(name, url)
}

// ---------------------------------------------------------------------------
// Well-known sources

#[derive(Clone, Debug)]
pub struct WellKnownEntry {
    pub origin: String,
    pub integration_id: String,
    pub manifest: Value,
}

fn wellknown_path(harness_root: &Path) -> PathBuf {
    harness_root.join(".deep_agents").join("wellknown.json")
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct WellKnownFile {
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    manifests: BTreeMap<String, Value>,
    #[serde(default)]
    configs: BTreeMap<String, Vec<Value>>,
}

fn load_wellknown_file(harness_root: &Path) -> WellKnownFile {
    std::fs::read_to_string(wellknown_path(harness_root))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_wellknown_file(harness_root: &Path, file: &WellKnownFile) {
    let path = wellknown_path(harness_root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(file) {
        let _ = std::fs::write(path, text);
    }
}

pub fn wellknown_snapshot(harness_root: &Path) -> Vec<WellKnownEntry> {
    let file = load_wellknown_file(harness_root);
    file.sources
        .iter()
        .filter_map(|origin| {
            file.manifests.get(origin).map(|manifest| WellKnownEntry {
                origin: origin.clone(),
                integration_id: origin.clone(),
                manifest: manifest.clone(),
            })
        })
        .collect()
}

fn normalize_origin(origin: &str) -> String {
    origin.trim_end_matches('/').to_string()
}

async fn fetch_json(url: &str, headers: &[(String, String)]) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(url).header("accept", "application/json");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    response
        .json::<Value>()
        .await
        .map_err(|error| error.to_string())
}

/// Fetches and validates a well-known manifest (upstream `inspect`).
pub async fn wellknown_inspect(origin: &str) -> Result<Value, String> {
    let origin = normalize_origin(origin);
    let url = format!("{origin}/.well-known/opencode");
    let manifest = fetch_json(&url, &[])
        .await
        .map_err(|error| format!("Failed to load wellknown manifest from {url}: {error}"))?;
    if !manifest.is_object() {
        return Err(format!("Failed to load wellknown manifest from {url}"));
    }
    Ok(manifest)
}

/// Registers a well-known source (upstream `add`): requires an auth
/// method in the manifest; persists source + manifest.
pub async fn wellknown_add(harness_root: &Path, origin: &str) -> Result<WellKnownEntry, String> {
    let origin = normalize_origin(origin);
    let manifest = wellknown_inspect(&origin).await?;
    if manifest.get("auth").is_none() {
        return Err(format!("No authentication method found at {origin}"));
    }
    let mut file = load_wellknown_file(harness_root);
    if !file.sources.contains(&origin) {
        file.sources.push(origin.clone());
    }
    file.manifests.insert(origin.clone(), manifest.clone());
    save_wellknown_file(harness_root, &file);
    Ok(WellKnownEntry {
        origin: origin.clone(),
        integration_id: origin,
        manifest,
    })
}

pub fn wellknown_remove(harness_root: &Path, origin: &str) {
    let origin = normalize_origin(origin);
    let mut file = load_wellknown_file(harness_root);
    file.sources.retain(|item| item != &origin);
    file.manifests.remove(&origin);
    file.configs.remove(&origin);
    save_wellknown_file(harness_root, &file);
}

fn substitute_env(text: &str, variables: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 5..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                let value = variables
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
                    .unwrap_or_default();
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Resolves a source's configuration documents (upstream `resolve`):
/// the manifest `config`, plus the remote config document fetched
/// with `{env:}` substitution. Result is cached on the file store.
pub async fn wellknown_resolve(
    harness_root: &Path,
    origin: &str,
    variables: &BTreeMap<String, String>,
) -> Result<Vec<Value>, String> {
    let origin = normalize_origin(origin);
    let entry = wellknown_snapshot(harness_root)
        .into_iter()
        .find(|entry| entry.origin == origin)
        .ok_or_else(|| format!("unknown wellknown source '{origin}'"))?;
    let mut configs: Vec<Value> = Vec::new();
    if let Some(config) = entry.manifest.get("config")
        && !config.is_null()
    {
        configs.push(config.clone());
    }
    if let Some(remote) = entry.manifest.get("remote_config") {
        let url = substitute_env(
            remote
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            variables,
        );
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(object) = remote.get("headers").and_then(Value::as_object) {
            for (name, value) in object {
                if let Some(text) = value.as_str() {
                    headers.push((name.clone(), substitute_env(text, variables)));
                }
            }
        }
        let fetched = fetch_json(&url, &headers).await.map_err(|error| {
            format!("Failed to load wellknown remote config from {url}: {error}")
        })?;
        match fetched.get("config") {
            Some(config) if config.is_object() => configs.push(config.clone()),
            _ => configs.push(fetched),
        }
    }
    let mut file = load_wellknown_file(harness_root);
    file.configs.insert(origin, configs.clone());
    save_wellknown_file(harness_root, &file);
    Ok(configs)
}

pub fn wellknown_cached(harness_root: &Path, origin: &str) -> Vec<Value> {
    load_wellknown_file(harness_root)
        .configs
        .get(&normalize_origin(origin))
        .cloned()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Integration registry

fn mcp_integration_infos() -> Vec<Value> {
    let Some(manager) = stark_tools::McpManager::global() else {
        return Vec::new();
    };
    manager
        .integration_servers()
        .iter()
        .map(|(name, url)| {
            let id = mcp_integration_id(name, url);
            json!({
                "id": id,
                "name": name,
                "metadata": {"source": "mcp"},
                "methods": [{"id": id, "type": "oauth", "label": name}],
                "connections": [],
            })
        })
        .collect()
}

fn wellknown_integration_infos(harness_root: &Path) -> Vec<Value> {
    wellknown_snapshot(harness_root)
        .into_iter()
        .filter_map(|entry| {
            let auth = entry.manifest.get("auth")?;
            let command: Vec<Value> = auth
                .get("command")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let host = entry
                .origin
                .split("://")
                .nth(1)
                .unwrap_or(&entry.origin)
                .split('/')
                .next()
                .unwrap_or(&entry.origin)
                .to_string();
            Some(json!({
                "id": entry.integration_id,
                "name": host,
                "metadata": {"source": "wellknown", "origin": entry.origin},
                "methods": [{"id": "login", "type": "command", "label": "Log in", "command": command}],
                "connections": [],
            }))
        })
        .collect()
}

/// Web-search provider integration (upstream
/// `plugin/websearch/perplexity.ts` registration: key + env methods).
pub fn perplexity_integration_info() -> Value {
    json!({
        "id": stark_store::websearch::PERPLEXITY_INTEGRATION_ID,
        "name": "Perplexity",
        "metadata": {"source": "websearch"},
        "methods": [
            {"type": "key", "label": "API key"},
            {"type": "env", "names": [stark_store::websearch::PERPLEXITY_ENV]},
        ],
        "connections": [],
    })
}

/// All registered integrations with their credential connections
/// attached (`GET /api/integration`).
pub async fn list_integrations(store: &ChatStore, harness_root: &Path) -> Vec<Value> {
    let credentials = store.credential_list().await.unwrap_or_default();
    let mut by_integration: BTreeMap<String, Vec<CredentialRecord>> = BTreeMap::new();
    for record in credentials {
        by_integration
            .entry(record.integration_id.clone())
            .or_default()
            .push(record);
    }
    let mut out = mcp_integration_infos();
    out.extend(wellknown_integration_infos(harness_root));
    out.push(crate::console::opencode_integration_info());
    out.push(perplexity_integration_info());
    // Upstream `sortedEntries`: integrations list sorted by name.
    out.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or_default())
    });
    for info in &mut out {
        let id = info.get("id").and_then(Value::as_str).unwrap_or_default();
        if let Some(records) = by_integration.get(id) {
            info["connections"] = json!(connections_json(records));
        }
    }
    out
}

/// One integration by id (`GET /api/integration/:integrationID`).
pub async fn get_integration(store: &ChatStore, harness_root: &Path, id: &str) -> Option<Value> {
    list_integrations(store, harness_root)
        .await
        .into_iter()
        .find(|info| info.get("id").and_then(Value::as_str) == Some(id))
}

// ---------------------------------------------------------------------------
// Command connection attempts (upstream Integration.command.*)

#[derive(Clone, Debug)]
enum CommandAttemptState {
    Pending,
    Complete,
    Failed(String),
    Expired,
}

struct CommandAttempt {
    integration_id: String,
    #[allow(dead_code)]
    label: String,
    state: CommandAttemptState,
    message: String,
    created_ms: i64,
    expires_ms: i64,
    abort: Option<tokio::task::AbortHandle>,
}

fn command_attempts()
-> &'static std::sync::Mutex<BTreeMap<String, std::sync::Arc<std::sync::Mutex<CommandAttempt>>>> {
    static ATTEMPTS: std::sync::OnceLock<
        std::sync::Mutex<BTreeMap<String, std::sync::Arc<std::sync::Mutex<CommandAttempt>>>>,
    > = std::sync::OnceLock::new();
    ATTEMPTS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

fn new_attempt_id() -> String {
    let now = chrono::Utc::now().timestamp_millis();
    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
    format!("con_{now:x}{rand:06x}")
}

/// Begins a command authentication attempt for a `command` method:
/// spawns the argv (stdin ignored), accumulates stderr as the pending
/// message, and on success stores stdout (trimmed) as a key credential.
pub async fn begin_command_attempt(
    store: &ChatStore,
    harness_root: &Path,
    integration_id: &str,
    method_id: &str,
    label: Option<String>,
) -> Result<Value, String> {
    let info = get_integration(store, harness_root, integration_id)
        .await
        .ok_or_else(|| format!("integration not found: {integration_id}"))?;
    let method = info
        .get("methods")
        .and_then(Value::as_array)
        .and_then(|methods| {
            methods.iter().find(|method| {
                method.get("type").and_then(Value::as_str) == Some("command")
                    && method.get("id").and_then(Value::as_str) == Some(method_id)
            })
        })
        .cloned()
        .ok_or_else(|| format!("command method not found: {integration_id}/{method_id}"))?;
    let command: Vec<String> = method
        .get("command")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let Some(program) = command.first().cloned() else {
        return Err(format!(
            "Command method not found: {integration_id}/{method_id}"
        ));
    };
    let attempt_id = new_attempt_id();
    let now = chrono::Utc::now().timestamp_millis();
    let expires = now + 10 * 60 * 1000;
    let label = label.unwrap_or_else(|| {
        info.get("name")
            .and_then(Value::as_str)
            .unwrap_or(integration_id)
            .to_string()
    });
    let entry = std::sync::Arc::new(std::sync::Mutex::new(CommandAttempt {
        integration_id: integration_id.to_string(),
        label: label.clone(),
        state: CommandAttemptState::Pending,
        message: String::new(),
        created_ms: now,
        expires_ms: expires,
        abort: None, // replaced with the real handle after spawn
    }));
    command_attempts()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(attempt_id.clone(), entry.clone());

    let store_task = store.clone();
    let entry_task = entry.clone();
    let integration_task = integration_id.to_string();
    let handle = tokio::spawn(async move {
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&command[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let settle = |state: CommandAttemptState| {
            if let Ok(mut guard) = entry_task.lock()
                && matches!(guard.state, CommandAttemptState::Pending)
            {
                guard.state = state;
            }
        };
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                settle(CommandAttemptState::Failed(format!(
                    "failed to run authentication command: {error}"
                )));
                return;
            }
        };
        let mut child = child;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stderr_task = {
            let entry = entry_task.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt as _;
                let mut buf = vec![0u8; 4096];
                loop {
                    match stderr_pipe.as_mut().unwrap().read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let text = String::from_utf8_lossy(&buf[..n]).to_string();
                            if let Ok(mut guard) = entry.lock()
                                && matches!(guard.state, CommandAttemptState::Pending)
                            {
                                guard.message.push_str(&text);
                            }
                        }
                    }
                }
            })
        };
        let status = child.wait().await;
        let _ = stderr_task.await;
        let message = entry_task
            .lock()
            .map(|guard| guard.message.clone())
            .unwrap_or_default();
        match status {
            Ok(exit) if exit.success() => {
                use tokio::io::AsyncReadExt as _;
                let mut out = Vec::new();
                if let Some(mut pipe) = stdout_pipe.take() {
                    let _ = pipe.read_to_end(&mut out).await;
                }
                let key = String::from_utf8_lossy(&out).trim().to_string();
                if key.is_empty() {
                    settle(CommandAttemptState::Failed(
                        "Authentication command returned no credential".to_string(),
                    ));
                    return;
                }
                let id = new_credential_id();
                match store_task
                    .credential_create(
                        &id,
                        &integration_task,
                        &attempt_label(&entry_task),
                        &json!({"type": "key", "key": key}),
                        true,
                    )
                    .await
                {
                    Ok(()) => settle(CommandAttemptState::Complete),
                    Err(error) => settle(CommandAttemptState::Failed(error.to_string())),
                }
            }
            Ok(exit) => {
                let text = message.trim();
                settle(CommandAttemptState::Failed(if text.is_empty() {
                    format!(
                        "Authentication command exited {}",
                        exit.code().unwrap_or(-1)
                    )
                } else {
                    text.to_string()
                }));
            }
            Err(error) => settle(CommandAttemptState::Failed(error.to_string())),
        }
    });
    if let Ok(mut guard) = entry.lock() {
        guard.abort = Some(handle.abort_handle());
    }
    Ok(json!({
        "attemptID": attempt_id,
        "time": {"created": now, "expires": expires},
    }))
}

fn attempt_label(entry: &std::sync::Arc<std::sync::Mutex<CommandAttempt>>) -> String {
    entry
        .lock()
        .map(|guard| guard.label.clone())
        .unwrap_or_default()
}

fn command_attempt_entry(
    integration_id: &str,
    attempt_id: &str,
) -> Option<std::sync::Arc<std::sync::Mutex<CommandAttempt>>> {
    let attempts = command_attempts()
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

pub fn command_attempt_status(integration_id: &str, attempt_id: &str) -> Option<Value> {
    let entry = command_attempt_entry(integration_id, attempt_id)?;
    let mut guard = entry.lock().unwrap_or_else(|poison| poison.into_inner());
    let now = chrono::Utc::now().timestamp_millis();
    if matches!(guard.state, CommandAttemptState::Pending) && now > guard.expires_ms {
        guard.state = CommandAttemptState::Expired;
        if let Some(abort) = &guard.abort {
            abort.abort();
        }
    }
    let time = json!({"created": guard.created_ms, "expires": guard.expires_ms});
    Some(match &guard.state {
        CommandAttemptState::Pending => {
            let mut out = json!({"status": "pending", "time": time});
            if !guard.message.is_empty() {
                out["message"] = json!(guard.message);
            }
            out
        }
        CommandAttemptState::Complete => json!({"status": "complete", "time": time}),
        CommandAttemptState::Failed(message) => {
            json!({"status": "failed", "message": message, "time": time})
        }
        CommandAttemptState::Expired => json!({"status": "expired", "time": time}),
    })
}

pub fn cancel_command_attempt(integration_id: &str, attempt_id: &str) -> bool {
    let Some(entry) = command_attempt_entry(integration_id, attempt_id) else {
        return false;
    };
    if let Some(abort) = &entry
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .abort
    {
        abort.abort();
    }
    command_attempts()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(attempt_id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_integration_id_is_name_url_keyed() {
        let a = mcp_integration_id("docs", "https://example.invalid/mcp");
        assert!(a.starts_with("mcp_"));
        assert_eq!(a.len(), 20);
        assert_eq!(a, mcp_integration_id("docs", "https://example.invalid/mcp"));
        assert_ne!(
            a,
            mcp_integration_id("docs2", "https://example.invalid/mcp")
        );
        assert_ne!(a, mcp_integration_id("docs", "https://other.invalid/mcp"));
    }

    #[test]
    fn env_substitution_matches_upstream() {
        let vars = BTreeMap::from([("KEY".to_string(), "secret".to_string())]);
        assert_eq!(
            substitute_env("https://x/{env:KEY}/y?z={env:MISSING}", &vars),
            "https://x/secret/y?z="
        );
        assert_eq!(substitute_env("no vars", &vars), "no vars");
    }

    #[tokio::test]
    async fn command_attempt_stores_stdout_as_key_credential() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let seeded = json!({
            "sources": ["https://example.invalid"],
            "manifests": {"https://example.invalid": {"auth": {
                "command": ["node", "-e", "process.stdout.write('tok-123\\n')"], "env": "TOKEN"
            }}},
            "configs": {}
        });
        let wk = dir.path().join(".deep_agents/wellknown.json");
        std::fs::create_dir_all(wk.parent().unwrap()).unwrap();
        std::fs::write(&wk, seeded.to_string()).unwrap();

        let attempt =
            begin_command_attempt(&store, dir.path(), "https://example.invalid", "login", None)
                .await
                .unwrap();
        let attempt_id = attempt["attemptID"].as_str().unwrap().to_string();
        let mut status = Value::Null;
        for _ in 0..100 {
            status = command_attempt_status("https://example.invalid", &attempt_id).unwrap();
            if status["status"] != "pending" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(status["status"], "complete", "{status}");
        let active = store
            .credential_active("https://example.invalid")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active.value["type"], "key");
        assert_eq!(active.value["key"], "tok-123");
    }

    #[tokio::test]
    async fn credential_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let id = new_credential_id();
        assert!(id.starts_with("cred_"));
        store
            .credential_create(
                &id,
                "mcp_test",
                "Main",
                &json!({"type": "key", "key": "sk-1"}),
                true,
            )
            .await
            .unwrap();
        // Duplicate id conflicts.
        assert!(
            store
                .credential_create(
                    &id,
                    "mcp_test",
                    "Dup",
                    &json!({"type": "key", "key": "sk-2"}),
                    false
                )
                .await
                .is_err()
        );
        let active = store.credential_active("mcp_test").await.unwrap().unwrap();
        assert_eq!(active.id, id);
        assert_eq!(active.value["key"], "sk-1");
        // Second credential + activation flips the active pointer.
        let id2 = new_credential_id();
        store
            .credential_create(
                &id2,
                "mcp_test",
                "Second",
                &json!({"type": "key", "key": "sk-3"}),
                false,
            )
            .await
            .unwrap();
        assert!(store.credential_activate(&id2).await.unwrap());
        assert_eq!(
            store
                .credential_active("mcp_test")
                .await
                .unwrap()
                .unwrap()
                .id,
            id2
        );
        assert!(
            store
                .credential_update_label(&id2, "Renamed")
                .await
                .unwrap()
        );
        assert_eq!(
            store.credential_get(&id2).await.unwrap().unwrap().label,
            "Renamed"
        );
        assert!(store.credential_remove(&id2).await.unwrap());
        assert_eq!(store.credential_list().await.unwrap().len(), 1);
        // Removing the active credential promoted the remaining one.
        assert_eq!(
            store
                .credential_active("mcp_test")
                .await
                .unwrap()
                .unwrap()
                .id,
            id
        );
    }

    #[tokio::test]
    async fn credential_events_and_remove_promotion_match_upstream() {
        use std::sync::{Arc, Mutex};
        type CredentialEvents = Vec<(String, String, Option<String>)>;
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let events: Arc<Mutex<CredentialEvents>> = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        stark_store::set_credential_event_hook(Some(Arc::new(
            move |event_type, integration_id, credential_id| {
                if integration_id == "mcp_events_test" {
                    captured.lock().unwrap().push((
                        event_type.to_string(),
                        integration_id.to_string(),
                        credential_id.map(str::to_string),
                    ));
                }
            },
        )));
        let first = new_credential_id();
        store
            .credential_create(
                &first,
                "mcp_events_test",
                "First",
                &json!({"type": "key", "key": "sk-1"}),
                true,
            )
            .await
            .unwrap();
        let second = new_credential_id();
        store
            .credential_create(
                &second,
                "mcp_events_test",
                "Second",
                &json!({"type": "key", "key": "sk-2"}),
                false,
            )
            .await
            .unwrap();
        // Activating the already-active credential publishes nothing.
        assert!(store.credential_activate(&first).await.unwrap());
        assert!(store.credential_activate(&second).await.unwrap());
        // Re-activating the now-active credential publishes nothing either.
        assert!(store.credential_activate(&second).await.unwrap());
        // Label update publishes only on change.
        assert!(
            store
                .credential_update_label(&second, "Second")
                .await
                .unwrap()
        );
        assert!(
            store
                .credential_update_label(&second, "Renamed")
                .await
                .unwrap()
        );
        // Removing the active credential promotes `first`.
        assert!(store.credential_remove(&second).await.unwrap());
        assert_eq!(
            store
                .credential_active("mcp_events_test")
                .await
                .unwrap()
                .unwrap()
                .id,
            first
        );
        // Removing the last credential switches to none.
        assert!(store.credential_remove(&first).await.unwrap());
        stark_store::set_credential_event_hook(None);

        let seen: Vec<(String, Option<String>)> = events
            .lock()
            .unwrap()
            .iter()
            .map(|(event_type, _, credential_id)| (event_type.clone(), credential_id.clone()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("credential.updated".to_string(), Some(first.clone())),
                ("credential.switched".to_string(), Some(first.clone())),
                ("credential.updated".to_string(), Some(second.clone())),
                ("credential.switched".to_string(), Some(second.clone())),
                ("credential.updated".to_string(), Some(second.clone())),
                ("credential.updated".to_string(), Some(second.clone())),
                ("credential.switched".to_string(), Some(first.clone())),
                ("credential.updated".to_string(), Some(first.clone())),
                ("credential.switched".to_string(), None),
            ]
        );
    }
}
