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
//! Provider integrations (Console/Go sign-in) land with the OAuth
//! depth slice. Connection attempts (OAuth/command) live in the
//! follow-up slice; this module owns discovery + credential storage
//! + the key/external connect paths.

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
                "label": record.label,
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
pub fn mcp_integration_id(name: &str, url: &str) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(format!("{name}\u{0}{url}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("mcp_{}", &hex[..16])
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
    }
}
