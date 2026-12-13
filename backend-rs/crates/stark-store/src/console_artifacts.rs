//! Console artifacts transport — the HTTP half of upstream
//! `packages/core/src/plugin/provider/opencode-artifacts.ts`
//! (MIT, OpenCode authors): authenticated sender with upstream
//! refusal mapping, prepare → blob upload → publish, read
//! (inline texts + blob downloads), delete, slug rules, and the
//! workspace destination naming. Bundle/entry policy stays in
//! stark-tools (the artifact service owns it).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/plugin/provider/opencode-artifacts.ts):
//! artifact shares do not register a comments watch here (the
//! watches hub is server-side; publishing with a session id does
//! not auto-watch in this slice).

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use crate::ChatStore;
use serde_json::{Value, json};

/// Upstream `slugify`: lowercase, non-alphanumerics to dashes,
/// collapsed and trimmed, at most 54 chars.
pub fn slugify(title: &str) -> Option<String> {
    let lowered = title.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let mut slug = slug.trim_matches('-').to_string();
    slug.truncate(54);
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() { None } else { Some(slug) }
}

/// Create slug (upstream): slugified title (≤47 chars, dash-trimmed)
/// plus the artifact id suffix.
pub fn create_slug(title: &str, id: &str) -> String {
    let base = slugify(title).unwrap_or_else(|| "artifact".to_string());
    let mut trimmed = base.chars().take(47).collect::<String>();
    while trimmed.ends_with('-') {
        trimmed.pop();
    }
    let suffix: String = id
        .chars()
        .rev()
        .take(6)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>()
        .to_lowercase();
    format!(
        "{}-{suffix}",
        if trimmed.is_empty() {
            "artifact"
        } else {
            &trimmed
        }
    )
}

fn slug_key(id: &str) -> String {
    format!("artifact-slug:{id}")
}

pub async fn slug_get(store: &ChatStore, id: &str) -> Option<String> {
    store
        .plugin_kv_get("opencode.artifacts", &slug_key(id))
        .await
        .ok()
        .flatten()
        .and_then(|value| value.as_str().map(str::to_string))
}

pub async fn slug_set(store: &ChatStore, id: &str, slug: &str) {
    let _ = store
        .plugin_kv_set("opencode.artifacts", &slug_key(id), &json!(slug))
        .await;
}

pub async fn slug_remove(store: &ChatStore, id: &str) {
    let _ = store
        .plugin_kv_remove("opencode.artifacts", &slug_key(id))
        .await;
}

/// Upstream `workspaceOf`.
pub fn workspace_of(value: &Value) -> Result<String, String> {
    if value.get("type").and_then(Value::as_str) == Some("external") {
        return Err("OpenCode Console is not connected".to_string());
    }
    let metadata = value.get("metadata").cloned().unwrap_or(Value::Null);
    let workspace = metadata
        .get("orgID")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            (value.get("type").and_then(Value::as_str) == Some("key")).then(|| {
                use sha2::Digest as _;
                let key = value.get("key").and_then(Value::as_str).unwrap_or("");
                let digest = sha2::Sha256::digest(key.as_bytes());
                format!("key-{}", &hex_encode(&digest)[..12])
            })
        })
        .or_else(|| {
            metadata
                .get("accountID")
                .and_then(Value::as_str)
                .map(|account| format!("account-{account}"))
        });
    let Some(workspace) = workspace else {
        return Err("OpenCode Console's sign-in names no workspace".to_string());
    };
    let server = crate::console_access::console_server(value);
    if server == crate::console_access::DEFAULT_SERVER {
        Ok(format!("console:{workspace}"))
    } else {
        let host = reqwest::Url::parse(&server)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_default();
        Ok(format!("console:{host}:{workspace}"))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn sender(
    store: &ChatStore,
) -> Result<(reqwest::Client, String, Vec<(String, String)>), String> {
    let record = store
        .credential_active(crate::console_access::INTEGRATION_ID)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "OpenCode Console is not connected".to_string())?;
    let value = crate::console_access::effective_console_credential(store, &record).await?;
    if value.get("type").and_then(Value::as_str) == Some("external") {
        return Err("OpenCode Console is not connected".to_string());
    }
    let server =
        crate::console_access::normalize_server(&crate::console_access::console_server(&value))
            .unwrap_or_else(|_| crate::console_access::console_server(&value));
    Ok((
        reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|error| error.to_string())?,
        server,
        crate::console_access::console_headers(&value),
    ))
}

/// Destination workspace string for a credential (upstream
/// `workspaceOf` at publish time).
pub async fn destination_workspace(store: &ChatStore) -> Result<String, String> {
    let record = store
        .credential_active(crate::console_access::INTEGRATION_ID)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "OpenCode Console is not connected".to_string())?;
    let value = crate::console_access::effective_console_credential(store, &record).await?;
    workspace_of(&value)
}

#[allow(clippy::too_many_arguments)]
async fn send(
    client: &reqwest::Client,
    server: &str,
    headers: &[(String, String)],
    slug: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    bytes_body: Option<&[u8]>,
) -> Result<Value, String> {
    let mut request = match method {
        "POST" => client.post(format!("{server}{path}")),
        "PUT" => client.put(format!("{server}{path}")),
        "DELETE" => client.delete(format!("{server}{path}")),
        _ => client.get(format!("{server}{path}")),
    }
    .header("accept", "application/json");
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(bytes) = bytes_body {
        request = request
            .header("content-type", "application/octet-stream")
            .body(bytes.to_vec());
    } else if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    if (200..300).contains(&status) || (method == "DELETE" && status == 404) {
        return Ok(value);
    }
    if let Some(owner) = value.get("owner").and_then(Value::as_str) {
        return Err(format!(
            "{owner} already shared an OpenCode Console artifact named {slug}; give this one another title"
        ));
    }
    if status == 404 {
        return Err(if method == "GET" {
            format!("OpenCode Console has no artifact named {slug}")
        } else {
            "Artifacts are off for this OpenCode Console workspace".to_string()
        });
    }
    Err(value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("OpenCode Console answered {status}")))
}

/// Uploads missing blobs then publishes (upstream `publish`).
pub async fn publish(
    store: &ChatStore,
    slug: &str,
    title: &str,
    files: &BTreeMap<String, Vec<u8>>,
    replace: bool,
    session_id: Option<&str>,
) -> Result<String, String> {
    let (client, server, headers) = sender(store).await?;
    let mut prepared_files: Vec<Value> = Vec::new();
    let mut by_hash: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in files {
        use sha2::Digest as _;
        let hash = hex_encode(&sha2::Sha256::digest(bytes));
        prepared_files.push(json!({"path": path, "sha256": hash, "bytes": bytes.len()}));
        by_hash.entry(hash).or_insert_with(|| bytes.clone());
    }
    let mut prepare_body = json!({"slug": slug, "files": prepared_files});
    if replace {
        prepare_body["replace"] = json!(true);
    }
    let prepared = send(
        &client,
        &server,
        &headers,
        slug,
        "POST",
        "/api/artifacts/prepare",
        Some(&prepare_body),
        None,
    )
    .await?;
    let missing: HashSet<String> = prepared
        .get("missing")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for (hash, bytes) in by_hash.iter().filter(|(hash, _)| missing.contains(*hash)) {
        send(
            &client,
            &server,
            &headers,
            slug,
            "PUT",
            &format!("/api/artifacts/blobs/{hash}"),
            None,
            Some(bytes),
        )
        .await?;
    }
    let mut publish_body = json!({
        "title": title.chars().take(200).collect::<String>().trim().to_string(),
        "files": prepared_files
            .iter()
            .map(|file| json!({"path": file["path"], "sha256": file["sha256"]}))
            .collect::<Vec<_>>(),
    });
    if replace {
        publish_body["replace"] = json!(true);
    }
    if let Some(session_id) = session_id {
        publish_body["sessionID"] = json!(session_id);
    }
    let published = send(
        &client,
        &server,
        &headers,
        slug,
        "PUT",
        &format!("/api/artifacts/{slug}"),
        Some(&publish_body),
        None,
    )
    .await?;
    Ok(published
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// Reads an artifact's files (inline texts + blob downloads).
pub async fn read_files(
    store: &ChatStore,
    slug: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let (client, server, headers) = sender(store).await?;
    let listing = send(
        &client,
        &server,
        &headers,
        slug,
        "GET",
        &format!("/api/artifacts/{slug}/files"),
        None,
        None,
    )
    .await?;
    let revision = listing.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for file in listing
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let path = file
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(text) = file.get("text").and_then(Value::as_str) {
            out.insert(path, text.as_bytes().to_vec());
        } else {
            let hash = file.get("sha256").and_then(Value::as_str).unwrap_or("");
            let bytes = send_bytes(
                &client,
                &server,
                &headers,
                slug,
                &format!("/api/artifacts/{slug}/blobs/{hash}?revision={revision}"),
            )
            .await?;
            out.insert(path, bytes);
        }
    }
    Ok(out)
}

async fn send_bytes(
    client: &reqwest::Client,
    server: &str,
    headers: &[(String, String)],
    slug: &str,
    path: &str,
) -> Result<Vec<u8>, String> {
    let mut request = client
        .get(format!("{server}{path}"))
        .header("accept", "*/*");
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "OpenCode Console answered {} for {slug}",
            response.status()
        ));
    }
    Ok(response
        .bytes()
        .await
        .map_err(|error| error.to_string())?
        .to_vec())
}

/// Deletes an artifact (404 already-gone succeeds upstream).
pub async fn delete_artifact(store: &ChatStore, slug: &str) -> Result<(), String> {
    let (client, server, headers) = sender(store).await?;
    send(
        &client,
        &server,
        &headers,
        slug,
        "DELETE",
        &format!("/api/artifacts/{slug}"),
        None,
        None,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_matches_upstream_rules() {
        assert_eq!(slugify("Hello World!").as_deref(), Some("hello-world"));
        assert_eq!(slugify("  --A--b--  ").as_deref(), Some("a-b"));
        assert_eq!(slugify(""), None);
        assert_eq!(slugify("!!!"), None);
        let long = slugify(&"a".repeat(80)).unwrap();
        assert!(long.len() <= 54);
        assert!(!long.ends_with('-'));
        assert_eq!(create_slug("My App", "art_deadbeefcafe"), "my-app-efcafe");
    }

    #[test]
    fn workspace_of_matches_upstream() {
        let oauth = json!({
            "type": "oauth", "access": "t",
            "metadata": {"orgID": "org_1", "server": "https://opencode.ai/console"}
        });
        assert_eq!(workspace_of(&oauth).unwrap(), "console:org_1");
        let keyed = json!({"type": "key", "key": "secret-key"});
        let workspace = workspace_of(&keyed).unwrap();
        assert!(workspace.starts_with("console:key-"), "{workspace}");
        assert_eq!(workspace.len(), "console:key-".len() + 12);
        let other_server = json!({
            "type": "oauth", "access": "t",
            "metadata": {"orgID": "o", "server": "https://console.example.com/x"}
        });
        assert_eq!(
            workspace_of(&other_server).unwrap(),
            "console:console.example.com:o"
        );
        assert!(workspace_of(&json!({"type": "external"})).is_err());
    }
}
