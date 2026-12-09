//! Cloud handoffs: move chats, workspaces, and group projects to a VPS.
//!
//! A handoff is a scoped package, not a full backup. It carries:
//! - the selected chat(s) with messages, rollouts, and upload attachments,
//! - the portable workspace record (`id`/`rel`/`repo`/branch),
//! - the work folder snapshot (git bundle + local patch, or a filtered tree),
//! - workspace memory, and for group projects the `.gp` board snapshot.
//!
//! Flow: `POST /api/cloud/send` records a `queued` handoff and builds/pushes it
//! in the background. When `STARK_CLOUD_URL` + `STARK_CLOUD_TOKEN` (or the
//! saved Cloud settings) are configured the package is pushed to
//! `POST /api/cloud/receive`; otherwise it stays `staged` with its package path.
//! The receiver imports by id, so canvas watches, delegations, and group
//! worker chats keep working.
//!
//! Secrets never travel: `.env`, jobs, checkpoints, logs, voice models, and
//! SQLite sidecars are excluded. Attachment files are included only for the
//! chats in the handoff.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zip::write::SimpleFileOptions;

pub const HANDOFF_FORMAT: u32 = 2;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_WORKSPACE_TRANSFER_BYTES: u64 = 96 * 1024 * 1024;
const MAX_CHATS: usize = 300;
const MAX_OUT_PACKAGES: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudHandoff {
    pub id: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    pub workspace_id: String,
    pub workspace_rel: Option<String>,
    pub repo: Option<String>,
    pub branch: String,
    pub task: Option<String>,
    pub status: String,
    pub origin: String,
    pub package: String,
    pub error: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub remote_id: Option<String>,
    #[serde(default)]
    pub remote_status: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub run_error: Option<String>,
    #[serde(default)]
    pub chats: usize,
    #[serde(default)]
    pub start: bool,
    #[serde(default)]
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub local_paused: bool,
    /// Last state observed on the receiving server (`running`, `paused`,
    /// `finished`, `failed`, ...). Refreshed by `/api/cloud/handoffs?sync=1`.
    #[serde(default)]
    pub remote_state: Option<String>,
    /// True while the receiving server still reports an active run.
    #[serde(default)]
    pub remote_run: bool,
    #[serde(default)]
    pub remote_checked_at: Option<String>,
    /// Set after the receiver's work has been brought back locally.
    #[serde(default)]
    pub pulled_at: Option<String>,
    #[serde(default)]
    pub return_branch: Option<String>,
    #[serde(default)]
    pub return_path: Option<String>,
    #[serde(default)]
    pub return_note: Option<String>,
    #[serde(default)]
    pub return_stat: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn default_kind() -> String {
    "chat".to_string()
}

#[derive(Debug, Clone)]
pub struct SendRequest {
    pub chat_id: Option<String>,
    pub workspace_id: String,
    pub group_id: Option<String>,
    pub task: Option<String>,
    pub branch: Option<String>,
    pub start: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ReceiveResult {
    pub handoff: CloudHandoff,
    pub task: Option<String>,
    pub start: bool,
}
fn cloud_dir(harness_root: &Path) -> PathBuf {
    harness_root.join(".deep_agents").join("cloud")
}

fn handoffs_path(harness_root: &Path) -> PathBuf {
    cloud_dir(harness_root).join("handoffs.json")
}

fn config_path(harness_root: &Path) -> PathBuf {
    cloud_dir(harness_root).join("config.json")
}

fn secret_path(harness_root: &Path) -> PathBuf {
    harness_root
        .join(".deep_agents")
        .join("secrets")
        .join("cloud.json")
}

/// Keep the handoff outbox bounded. Sends and returns can create large zips;
/// old ones are only useful for diagnostics or retry, so retain the newest
/// dozen and remove the rest.
fn prune_out_packages(harness_root: &Path) {
    let dir = cloud_dir(harness_root).join("out");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            let name = entry.file_name().to_string_lossy().to_string();
            Some((modified, name, path))
        })
        .collect();
    files.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    for (_, _, path) in files.into_iter().skip(MAX_OUT_PACKAGES) {
        let _ = std::fs::remove_file(path);
    }
}

fn tmp_dir(harness_root: &Path, id: &str) -> PathBuf {
    cloud_dir(harness_root).join("tmp").join(id)
}

fn handoff_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn load_handoffs_unlocked(harness_root: &Path) -> Vec<CloudHandoff> {
    std::fs::read_to_string(handoffs_path(harness_root))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<CloudHandoff>>(&text).ok())
        .unwrap_or_default()
}

pub fn load_handoffs(harness_root: &Path) -> Vec<CloudHandoff> {
    let _guard = handoff_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut handoffs = load_handoffs_unlocked(harness_root);
    handoffs.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    handoffs
}

fn save_handoffs_unlocked(harness_root: &Path, handoffs: &[CloudHandoff]) -> Result<(), String> {
    let dir = cloud_dir(harness_root);
    std::fs::create_dir_all(&dir).map_err(|error| format!("cannot create cloud dir: {error}"))?;
    let text = serde_json::to_string_pretty(handoffs)
        .map_err(|error| format!("cannot encode handoffs: {error}"))?;
    let path = handoffs_path(harness_root);
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, text).map_err(|error| format!("cannot write handoffs: {error}"))?;
    std::fs::rename(&temp, &path).map_err(|error| format!("cannot write handoffs: {error}"))?;
    Ok(())
}

fn upsert_handoff(harness_root: &Path, handoff: CloudHandoff) -> Result<(), String> {
    let _guard = handoff_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut handoffs = load_handoffs_unlocked(harness_root);
    if let Some(existing) = handoffs.iter_mut().find(|item| item.id == handoff.id) {
        *existing = handoff;
    } else {
        handoffs.push(handoff);
    }
    save_handoffs_unlocked(harness_root, &handoffs)
}

fn update_handoff<F>(harness_root: &Path, id: &str, edit: F) -> Result<CloudHandoff, String>
where
    F: FnOnce(&mut CloudHandoff),
{
    let _guard = handoff_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut handoffs = load_handoffs_unlocked(harness_root);
    let handoff = handoffs
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    edit(handoff);
    handoff.updated_at = now_iso();
    let value = handoff.clone();
    save_handoffs_unlocked(harness_root, &handoffs)?;
    Ok(value)
}

pub fn set_handoff_run(
    harness_root: &Path,
    id: &str,
    run_id: Option<String>,
    run_error: Option<String>,
    note: Option<String>,
) -> Result<CloudHandoff, String> {
    update_handoff(harness_root, id, |handoff| {
        handoff.run_id = run_id;
        handoff.run_error = run_error;
        if let Some(note) = note {
            handoff.note = Some(note);
        }
    })
}

/// Attach the chat a workspace handoff started on the receiver.
pub fn set_handoff_chat(
    harness_root: &Path,
    id: &str,
    chat_id: &str,
) -> Result<CloudHandoff, String> {
    update_handoff(harness_root, id, |handoff| {
        handoff.chat_id = Some(chat_id.to_string());
    })
}

/// URL-safe slug for branch names and labels.
pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for chunk in title
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|chunk| !chunk.is_empty())
    {
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(chunk);
    }
    if slug.is_empty() {
        slug.push_str("chat");
    }
    slug.chars().take(40).collect()
}

pub fn cloud_branch(title: &str, chat_id: Option<&str>) -> String {
    let slug = slugify(title);
    let short = chat_id
        .map(|id| {
            id.trim_start_matches("chat-")
                .trim_start_matches("del-")
                .chars()
                .take(6)
                .collect::<String>()
        })
        .filter(|short| !short.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..6].to_string());
    format!("cloud/{slug}-{short}")
}

pub(crate) fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn short_error(error: &str) -> String {
    error.chars().take(600).collect()
}

fn git(workspace: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_output(workspace, args)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_output(workspace: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(workspace).args(args);
    stark_sandbox::secrets::scrub_command(&mut command);
    let output = command
        .output()
        .map_err(|error| format!("git failed: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            stderr
        });
    }
    Ok(output)
}

/// Points `branch` at `HEAD` when the workspace is a git repo. Never checks
/// anything out, so local work is untouched. Non-repos are fine: the handoff
/// simply carries no branch.
pub fn ensure_cloud_branch(workspace_path: &Path, branch: &str) -> Result<bool, String> {
    if !workspace_path.is_dir() {
        return Ok(false);
    }
    if git(workspace_path, &["rev-parse", "--show-toplevel"]).is_err() {
        return Ok(false);
    }
    if git(workspace_path, &["rev-parse", "--verify", branch]).is_ok() {
        return Ok(true);
    }
    git(workspace_path, &["branch", branch, "HEAD"])?;
    Ok(true)
}

fn is_git_workspace(path: &Path) -> bool {
    path.is_dir() && git(path, &["rev-parse", "--is-inside-work-tree"]).is_ok()
}

fn has_git_head(path: &Path) -> bool {
    git(path, &["rev-parse", "--verify", "HEAD"]).is_ok()
}

fn add_bytes(
    zip: &mut zip::ZipWriter<std::fs::File>,
    name: &str,
    bytes: &[u8],
    options: SimpleFileOptions,
) -> Result<(), String> {
    zip.start_file(name, options)
        .map_err(|error| format!("cannot add {name}: {error}"))?;
    zip.write_all(bytes)
        .map_err(|error| format!("cannot write {name}: {error}"))?;
    Ok(())
}

fn add_file(
    zip: &mut zip::ZipWriter<std::fs::File>,
    name: &str,
    source: &Path,
    options: SimpleFileOptions,
) -> Result<u64, String> {
    let metadata =
        std::fs::metadata(source).map_err(|error| format!("cannot read {name}: {error}"))?;
    zip.start_file(name, options)
        .map_err(|error| format!("cannot add {name}: {error}"))?;
    let mut file =
        std::fs::File::open(source).map_err(|error| format!("cannot open {name}: {error}"))?;
    std::io::copy(&mut file, zip).map_err(|error| format!("cannot write {name}: {error}"))?;
    Ok(metadata.len())
}

// ---------------------------------------------------------------------------
// Cloud target config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CloudConfigFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    url: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CloudSecretFile {
    #[serde(default)]
    token: String,
}

#[derive(Debug, Clone)]
pub struct CloudTarget {
    pub url: String,
    pub token: String,
    pub source: String,
}

pub fn target(harness_root: &Path) -> Option<CloudTarget> {
    let file = std::fs::read_to_string(config_path(harness_root))
        .ok()
        .and_then(|text| serde_json::from_str::<CloudConfigFile>(&text).ok())
        .unwrap_or_default();
    let secret = std::fs::read_to_string(secret_path(harness_root))
        .ok()
        .and_then(|text| serde_json::from_str::<CloudSecretFile>(&text).ok())
        .unwrap_or_default();
    let env_url = std::env::var("STARK_CLOUD_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty());
    let env_token = std::env::var("STARK_CLOUD_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let (url, source) = if !file.url.trim().is_empty() && file.enabled {
        (
            file.url.trim().trim_end_matches('/').to_string(),
            "config".to_string(),
        )
    } else {
        let url = env_url?;
        (url, "env".to_string())
    };
    let token = if !secret.token.trim().is_empty() {
        secret.token.trim().to_string()
    } else {
        env_token.unwrap_or_default()
    };
    Some(CloudTarget { url, token, source })
}

pub fn public_host(harness_root: &Path) -> Option<String> {
    let target = target(harness_root)?;
    let url = reqwest::Url::parse(&target.url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// The connection details the desktop needs to switch its whole UI to the
/// cloud backend. Only loopback callers may read the token; see the handler.
pub fn connect_info(harness_root: &Path) -> Result<Value, String> {
    let target = target(harness_root).ok_or_else(|| "cloud is not configured".to_string())?;
    let url =
        reqwest::Url::parse(&target.url).map_err(|error| format!("invalid cloud URL: {error}"))?;
    if url.scheme() != "http" {
        return Err(
            "Direct desktop switching needs an http:// endpoint on your private network. Use the browser app for https."
                .to_string(),
        );
    }
    if url.path() != "/" && !url.path().is_empty() {
        return Err("Cloud URL must not include a path for desktop switching.".to_string());
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "Cloud URL has no host".to_string())?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "Cloud URL has no port".to_string())?;
    if target.token.trim().is_empty() {
        return Err("Cloud token is not set. Add it in Cloud settings.".to_string());
    }
    Ok(json!({
        "url": target.url,
        "host": host,
        "port": port,
        "token": target.token,
        "source": target.source,
    }))
}

/// Best-effort status of the configured cloud backend. The `?local=1` guard on
/// the receiver stops two machines that point at each other from recursing.
pub async fn remote_status(harness_root: &Path) -> Value {
    let Some(target) = target(harness_root) else {
        return json!({"ok": false, "configured": false});
    };
    if target.token.trim().is_empty() {
        return json!({"ok": false, "configured": true, "error": "Cloud token is not set."});
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(error) => return json!({"ok": false, "configured": true, "error": error.to_string()}),
    };
    let started = std::time::Instant::now();
    let response = client
        .get(format!("{}/api/cloud/status?local=1", target.url))
        .header("x-api-token", &target.token)
        .send()
        .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    let Ok(response) = response else {
        return json!({"ok": false, "configured": true, "error": "Cloud is unreachable."});
    };
    if !response.status().is_success() {
        return json!({
            "ok": false,
            "configured": true,
            "error": format!("Cloud rejected the token (HTTP {}).", response.status().as_u16())
        });
    }
    let value: Value = response.json().await.unwrap_or(Value::Null);
    let runs = value
        .get("runs")
        .and_then(Value::as_array)
        .map(|runs| runs.iter().take(10).cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    json!({
        "ok": true,
        "origin": value.get("origin").and_then(Value::as_str).unwrap_or("cloud"),
        "cap": value.get("cap").and_then(Value::as_i64).unwrap_or(0),
        "build": value.get("build").and_then(Value::as_str).unwrap_or(""),
        "app_version": value.get("app_version").and_then(Value::as_str).unwrap_or(""),
        "latency_ms": latency_ms,
        "runs": runs,
    })
}

pub fn config_report(harness_root: &Path) -> Value {
    let target = target(harness_root);
    json!({
        "configured": target.is_some(),
        "cloud_host": public_host(harness_root),
        "has_token": target.as_ref().is_some_and(|target| !target.token.trim().is_empty()),
        "url": target.as_ref().map(|target| target.url.clone()).unwrap_or_default(),
        "source": target.as_ref().map(|target| target.source.clone()).unwrap_or_else(|| "none".to_string()),
    })
}

pub fn save_config(
    harness_root: &Path,
    url: &str,
    token: Option<&str>,
    clear_token: bool,
) -> Result<Value, String> {
    let url = url.trim();
    let mut file = std::fs::read_to_string(config_path(harness_root))
        .ok()
        .and_then(|text| serde_json::from_str::<CloudConfigFile>(&text).ok())
        .unwrap_or_default();
    if url.is_empty() {
        file.url.clear();
        file.enabled = false;
    } else {
        let parsed =
            reqwest::Url::parse(url).map_err(|error| format!("invalid cloud URL: {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Cloud URL must start with http:// or https://".to_string());
        }
        if parsed.host_str().is_none() {
            return Err("Cloud URL has no host".to_string());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("Cloud URL must not contain credentials".to_string());
        }
        if parsed.path() != "/" && !parsed.path().is_empty() {
            return Err("Cloud URL must not include a path".to_string());
        }
        file.url = url.trim_end_matches('/').to_string();
        file.enabled = true;
    }
    file.version = HANDOFF_FORMAT;
    let dir = config_path(harness_root)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "invalid cloud config path".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
    atomic_write(&config_path(harness_root), text.as_bytes())?;

    if clear_token {
        let _ = std::fs::remove_file(secret_path(harness_root));
    } else if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        let secret = CloudSecretFile {
            token: token.to_string(),
        };
        let text = serde_json::to_string_pretty(&secret).map_err(|error| error.to_string())?;
        if let Some(parent) = secret_path(harness_root).parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        atomic_write(&secret_path(harness_root), text.as_bytes())?;
        restrict_private(&secret_path(harness_root));
    }
    Ok(config_report(harness_root))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    std::fs::rename(&temp, path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
    Ok(())
}

fn restrict_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

pub async fn test_target(harness_root: &Path) -> Result<Value, String> {
    let target = target(harness_root).ok_or_else(|| "cloud is not configured".to_string())?;
    if target.token.trim().is_empty() {
        return Err("Cloud token is not set.".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(format!("{}/api/health", target.url))
        .header("x-api-token", &target.token)
        .send()
        .await
        .map_err(|error| format!("Could not reach cloud: {error}"))?;
    let status = response.status();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "Cloud rejected the token (HTTP {}): {}",
            status.as_u16(),
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("no detail")
        ));
    }
    Ok(json!({
        "ok": value.get("ok").and_then(Value::as_bool).unwrap_or(false),
        "origin": value.get("origin").and_then(Value::as_str).unwrap_or("unknown"),
        "build": value.get("build").and_then(Value::as_str).unwrap_or(""),
        "app_version": value.get("app_version").and_then(Value::as_str).unwrap_or(""),
    }))
}

// ---------------------------------------------------------------------------
// Workspace resolution
// ---------------------------------------------------------------------------

fn resolve_workspace(
    registry: &stark_store::WorkspaceRegistry,
    id: &str,
) -> Result<stark_store::WorkspaceRecord, String> {
    // Legacy handoff ids (`ws-harness`, …) canonicalize onto the registered
    // projects; the harness project carries chats only (its folder is the
    // harness root, never transferred as workspace files).
    let canonical = stark_store::canonical_workspace_id(id);
    registry
        .get(&canonical)
        .ok_or_else(|| format!("unknown workspace '{id}'"))
}

fn resolve_or_add_workspace(
    registry: &stark_store::WorkspaceRegistry,
    id: &str,
    path: &str,
    name: &str,
) -> Result<stark_store::WorkspaceRecord, String> {
    let canonical = stark_store::canonical_workspace_id(id);
    if let Some(record) = registry.get(&canonical) {
        return Ok(record);
    }
    if matches!(
        canonical.as_str(),
        stark_store::HARNESS_WORKSPACE_ID | stark_store::DFD_WORKSPACE_ID
    ) {
        let _ = registry.ensure_canonical_projects();
        if let Some(record) = registry.get(&canonical) {
            return Ok(record);
        }
    }
    if !path.trim().is_empty() {
        if let Some(record) = registry.find_by_path(path) {
            return Ok(record);
        }
        if Path::new(path).is_dir() {
            return registry.add(path, name);
        }
    }
    Err(format!("unknown workspace '{id}'"))
}

// ---------------------------------------------------------------------------
// Send: build + push in the background
// ---------------------------------------------------------------------------

pub async fn begin_handoff(
    harness_root: &Path,
    store: &stark_store::ChatStore,
    groups: &stark_store::GroupStore,
    request: SendRequest,
) -> Result<CloudHandoff, String> {
    let registry = stark_store::WorkspaceRegistry::new(harness_root);
    let mut request = request;
    let mut note: Option<String> = None;
    let mut local_paused = false;
    let title;
    let kind;
    let start;

    if let Some(group_id) = request
        .group_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        kind = "group".to_string();
        let detail = groups.detail(group_id, 1).await?;
        title = detail
            .get("project")
            .and_then(|project| project.get("title"))
            .and_then(Value::as_str)
            .or_else(|| detail.get("title").and_then(Value::as_str))
            .filter(|title| !title.is_empty())
            .unwrap_or(group_id)
            .to_string();
        let was_running = detail
            .get("project")
            .and_then(|project| project.get("status"))
            .and_then(Value::as_str)
            .or_else(|| detail.get("status").and_then(Value::as_str))
            == Some("running");
        let origin_workspace = detail
            .get("project")
            .and_then(|project| project.get("origin_workspace_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !origin_workspace.is_empty() {
            // A group always belongs to its origin workspace; the Cloud panel's
            // last chat selection must not win.
            request.workspace_id = origin_workspace;
        } else if request.workspace_id.trim().is_empty() {
            request.workspace_id = detail
                .get("project")
                .and_then(|project| project.get("workspace_path"))
                .and_then(Value::as_str)
                .and_then(|path| registry.find_by_path(path))
                .map(|record| record.id)
                .unwrap_or_default();
        }
        // Pause first so the sender cannot claim new work while the package is
        // being built. The item already running is allowed to finish.
        let status = detail
            .get("project")
            .and_then(|project| project.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut final_status = status.clone();
        let remote_configured = target(harness_root).is_some();
        if remote_configured && matches!(status.as_str(), "running" | "planning") {
            groups.update(group_id, "pause", &json!({})).await?;
            local_paused = true;
            let mut active = true;
            for _ in 0..40 {
                let latest = groups.detail(group_id, 1).await?;
                final_status = latest
                    .get("project")
                    .and_then(|project| project.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                active = latest
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .any(|item| item.get("status").and_then(Value::as_str) == Some("doing"))
                    })
                    .unwrap_or(false);
                if !active {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if active {
                return Err(
                    "The project still has an item running. Wait for it to finish or stop the project, then send again."
                        .to_string(),
                );
            }
        }
        if local_paused {
            note = Some("Local project paused after the handoff.".to_string());
        } else if !remote_configured && matches!(status.as_str(), "running" | "planning") {
            note = Some(
                "No cloud target is configured; the local project keeps running while the package stages."
                    .to_string(),
            );
        }
        start = request
            .start
            .unwrap_or(was_running && final_status != "done");
        request.start = Some(start);
    } else if let Some(chat_id) = request
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        kind = "chat".to_string();
        let chat = store
            .get_chat(chat_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("unknown chat '{chat_id}'"))?;
        title = chat
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or("Chat")
            .to_string();
        if request.workspace_id.trim().is_empty() {
            request.workspace_id = chat
                .get("workspaceId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        start = request.start.unwrap_or(request.task.is_some());
    } else {
        kind = "workspace".to_string();
        let record = resolve_workspace(&registry, &request.workspace_id)?;
        title = record.name;
        start = request.start.unwrap_or(false);
    }
    request.start = Some(start);

    let record = resolve_or_add_workspace(&registry, &request.workspace_id, "", &title)?;
    let is_harness = record.id == stark_store::HARNESS_WORKSPACE_ID;
    if record.path.is_empty() && !is_harness {
        return Err(format!("workspace '{}' has no folder", record.id));
    }
    let branch = request
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            cloud_branch(
                &title,
                request.group_id.as_deref().or(request.chat_id.as_deref()),
            )
        });
    let workspace_path = PathBuf::from(&record.path);
    if !is_harness {
        let _ = ensure_cloud_branch(&workspace_path, &branch);
    }

    let id = format!(
        "handoff-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let handoff = CloudHandoff {
        id: id.clone(),
        kind,
        title,
        chat_id: request.chat_id.clone(),
        group_id: request.group_id.clone(),
        workspace_id: record.id.clone(),
        workspace_rel: record.rel.clone(),
        repo: record.repo.clone(),
        branch,
        task: request.task.clone(),
        status: "queued".to_string(),
        origin: crate::server_origin(),
        package: String::new(),
        error: None,
        note,
        remote_id: None,
        remote_status: None,
        run_id: None,
        run_error: None,
        chats: 0,
        start,
        workspace_mode: None,
        local_paused,
        remote_state: None,
        remote_run: false,
        remote_checked_at: None,
        pulled_at: None,
        return_branch: None,
        return_path: None,
        return_note: None,
        return_stat: None,
        created_at: now_iso(),
        updated_at: now_iso(),
    };
    upsert_handoff(harness_root, handoff.clone())?;

    let job = HandoffJob {
        harness_root: harness_root.to_path_buf(),
        store: store.clone(),
        groups: groups.clone(),
        request,
        id: id.clone(),
    };
    tokio::spawn(async move {
        let harness_root = job.harness_root.clone();
        let id = job.id.clone();
        let groups = job.groups.clone();
        if let Err(error) = run_handoff_job(job).await {
            if let Some(handoff) = load_handoffs(&harness_root)
                .into_iter()
                .find(|handoff| handoff.id == id)
                && handoff.local_paused
                && let Some(group_id) = handoff.group_id.as_deref()
            {
                let _ = groups.update(group_id, "resume", &json!({})).await;
            }
            let _ = update_handoff(&harness_root, &id, |handoff| {
                handoff.status = "failed".to_string();
                handoff.error = Some(short_error(&error));
            });
        }
    });
    Ok(handoff)
}

struct HandoffJob {
    harness_root: PathBuf,
    store: stark_store::ChatStore,
    groups: stark_store::GroupStore,
    request: SendRequest,
    id: String,
}

async fn run_handoff_job(job: HandoffJob) -> Result<(), String> {
    update_handoff(&job.harness_root, &job.id, |handoff| {
        handoff.status = "packaging".to_string();
        handoff.error = None;
    })?;
    let data = collect_package_data(&job).await?;
    let out_dir = cloud_dir(&job.harness_root).join("out");
    std::fs::create_dir_all(&out_dir).map_err(|error| error.to_string())?;
    let package_path = out_dir.join(format!("{}.zip", job.id));
    let package_name = format!("{}.zip", job.id);
    let manifest = data.manifest.clone();
    let package_for_build = package_path.clone();
    let built = tokio::task::spawn_blocking(move || write_package(data, &package_for_build))
        .await
        .map_err(|error| format!("package worker stopped: {error}"))??;
    let _ = tokio::fs::remove_dir_all(&tmp_dir(&job.harness_root, &job.id)).await;

    update_handoff(&job.harness_root, &job.id, |handoff| {
        handoff.package = package_name;
        handoff.chats = built.chats;
        handoff.workspace_mode = built.workspace_mode.clone();
        handoff.status = if target(&job.harness_root).is_some() {
            "sending".to_string()
        } else {
            "staged".to_string()
        };
        if handoff.status == "staged" {
            handoff.note = Some(
                "VPS is not configured. The package is ready to carry over, or set a target in Cloud settings."
                    .to_string(),
            );
        }
    })?;

    if target(&job.harness_root).is_none() {
        resume_local_group_if_needed(&job).await;
        prune_out_packages(&job.harness_root);
        return Ok(());
    }
    match push_package(&job.harness_root, &package_path).await {
        Ok(remote) => {
            update_handoff(&job.harness_root, &job.id, |handoff| {
                handoff.status = "sent".to_string();
                handoff.remote_id = remote.get("id").and_then(Value::as_str).map(str::to_string);
                if handoff.chat_id.is_none() {
                    handoff.chat_id = remote
                        .get("chat_id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                handoff.remote_status = remote
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(run_id) = remote.get("run_id").and_then(Value::as_str) {
                    handoff.run_id = Some(run_id.to_string());
                }
                if let Some(run_error) = remote.get("run_error").and_then(Value::as_str) {
                    handoff.run_error = Some(run_error.to_string());
                }
                handoff.error = None;
                handoff.note = Some(match handoff.kind.as_str() {
                    "group" => "Sent. The cloud board continues on the VPS.".to_string(),
                    "workspace" => format!(
                        "Sent {} chat(s). Open the cloud backend to continue.",
                        manifest
                            .get("counts")
                            .and_then(|counts| counts.get("chats"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                    ),
                    _ => "Sent. Open the cloud backend to continue this chat.".to_string(),
                });
            })?;
        }
        Err(error) => {
            resume_local_group_if_needed(&job).await;
            update_handoff(&job.harness_root, &job.id, |handoff| {
                handoff.status = "failed".to_string();
                handoff.error = Some(short_error(&error));
            })?;
        }
    }
    prune_out_packages(&job.harness_root);
    Ok(())
}

async fn resume_local_group_if_needed(job: &HandoffJob) {
    let handoff = load_handoffs(&job.harness_root)
        .into_iter()
        .find(|handoff| handoff.id == job.id);
    let Some(handoff) = handoff else {
        return;
    };
    if !handoff.local_paused {
        return;
    }
    if let Some(group_id) = handoff.group_id.as_deref() {
        let _ = job.groups.update(group_id, "resume", &json!({})).await;
    }
}

struct PackageData {
    manifest: Value,
    chats: Vec<(String, Value)>,
    rollouts: Vec<(String, Vec<u8>)>,
    uploads: Vec<(String, PathBuf)>,
    memory: Option<Vec<u8>>,
    group_files: Vec<(String, PathBuf)>,
    workspace_files: Vec<(String, PathBuf)>,
    temp_dir: PathBuf,
}

struct BuiltPackage {
    chats: usize,
    workspace_mode: Option<String>,
}

fn write_package(data: PackageData, path: &Path) -> Result<BuiltPackage, String> {
    let file =
        std::fs::File::create(path).map_err(|error| format!("cannot create package: {error}"))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut total: u64 = 0;
    add_bytes(
        &mut zip,
        "manifest.json",
        serde_json::to_vec_pretty(&data.manifest)
            .map_err(|error| format!("cannot encode manifest: {error}"))?
            .as_slice(),
        options,
    )?;
    total += serde_json::to_vec(&data.manifest)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0);
    for (chat_id, chat) in &data.chats {
        let bytes = serde_json::to_vec_pretty(chat)
            .map_err(|error| format!("cannot encode chat {chat_id}: {error}"))?;
        add_bytes(&mut zip, &format!("chats/{chat_id}.json"), &bytes, options)?;
        total += bytes.len() as u64;
    }
    for (chat_id, bytes) in &data.rollouts {
        add_bytes(
            &mut zip,
            &format!("rollouts/{chat_id}.jsonl"),
            bytes,
            options,
        )?;
        total += bytes.len() as u64;
    }
    for (name, source) in &data.uploads {
        total += add_file(&mut zip, name, source, options)?;
        check_package_size(total)?;
    }
    if let Some(memory) = &data.memory {
        add_bytes(&mut zip, "memory.md", memory, options)?;
        total += memory.len() as u64;
    }
    for (name, source) in &data.group_files {
        total += add_file(&mut zip, name, source, options)?;
        check_package_size(total)?;
    }
    for (name, source) in &data.workspace_files {
        total += add_file(&mut zip, name, source, options)?;
        check_package_size(total)?;
    }
    zip.finish()
        .map_err(|error| format!("cannot finish package: {error}"))?;
    let _ = std::fs::remove_dir_all(&data.temp_dir);
    Ok(BuiltPackage {
        chats: data.chats.len(),
        workspace_mode: data
            .manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("mode"))
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn check_package_size(total: u64) -> Result<(), String> {
    if total > MAX_PACKAGE_BYTES {
        return Err(format!(
            "handoff package is too large ({} MiB max). Push the repository to its remote, or move a smaller workspace.",
            MAX_PACKAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

async fn collect_package_data(job: &HandoffJob) -> Result<PackageData, String> {
    let harness_root = &job.harness_root;
    let registry = stark_store::WorkspaceRegistry::new(harness_root);
    let record = resolve_workspace(&registry, &job.request.workspace_id)?;
    let kind = job
        .request
        .group_id
        .as_deref()
        .map(|_| "group")
        .unwrap_or_else(|| {
            if job.request.chat_id.is_some() {
                "chat"
            } else {
                "workspace"
            }
        })
        .to_string();
    let title = {
        let value = load_handoffs(harness_root)
            .into_iter()
            .find(|handoff| handoff.id == job.id)
            .map(|handoff| handoff.title)
            .unwrap_or_default();
        if value.is_empty() {
            record.name.clone()
        } else {
            value
        }
    };
    let branch = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == job.id)
        .map(|handoff| handoff.branch)
        .unwrap_or_else(|| cloud_branch(&title, job.request.chat_id.as_deref()));
    let start = job.request.start.unwrap_or(false);
    let task = job.request.task.clone();

    let mut chat_ids: Vec<String> = Vec::new();
    if let Some(chat_id) = job.request.chat_id.as_deref() {
        chat_ids.push(chat_id.to_string());
    } else if let Some(group_id) = job.request.group_id.as_deref() {
        for id in job
            .groups
            .cloud_chat_ids(group_id)
            .await
            .unwrap_or_default()
        {
            if !chat_ids.contains(&id) {
                chat_ids.push(id);
            }
        }
    } else {
        for chat in job.store.list_chats(&record.id).await {
            if let Some(id) = chat.get("id").and_then(Value::as_str) {
                chat_ids.push(id.to_string());
            }
        }
    }
    chat_ids.truncate(MAX_CHATS);

    let mut chats = Vec::new();
    let mut rollouts = Vec::new();
    let mut uploads = Vec::new();
    for chat_id in &chat_ids {
        let Some(chat) = job
            .store
            .get_chat(chat_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            if kind == "chat" {
                return Err(format!("unknown chat '{chat_id}'"));
            }
            continue;
        };
        if let Some(rollout) = stark_store::rollout::find_rollout(harness_root, chat_id)
            && let Ok(bytes) = std::fs::read(rollout)
            && !bytes.is_empty()
        {
            rollouts.push((chat_id.clone(), bytes));
        }
        collect_uploads(harness_root, &record.id, chat_id, &mut uploads);
        chats.push((chat_id.clone(), chat));
    }
    if kind == "chat" && chats.is_empty() {
        return Err("the selected chat has no snapshot".to_string());
    }

    let memory = std::fs::read(
        harness_root
            .join(".deep_agents")
            .join("memory")
            .join(&record.id)
            .join("MEMORY.md"),
    )
    .ok()
    .filter(|bytes| !bytes.is_empty());

    let temp_dir = tmp_dir(harness_root, &job.id);
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).map_err(|error| error.to_string())?;

    let mut group_files = Vec::new();
    if let Some(group_id) = job.request.group_id.as_deref() {
        job.groups
            .snapshot_db(group_id, &temp_dir.join("group-state.db"))
            .await?;
        let group_source = job.groups.root().join(group_id);
        collect_group_files(&group_source, &temp_dir.join("group"), &mut group_files)?;
    }

    let workspace_path = PathBuf::from(&record.path);
    let (workspace_files, workspace_mode) =
        if record.id == stark_store::HARNESS_WORKSPACE_ID || !workspace_path.is_dir() {
            (Vec::new(), None)
        } else {
            prepare_workspace_transfer(&workspace_path, &temp_dir, &branch)?
        };

    let manifest = json!({
        "format": HANDOFF_FORMAT,
        "kind": kind,
        "id": job.id,
        "chat_id": job.request.chat_id,
        "group_id": job.request.group_id,
        "title": title,
        "workspace": {
            "id": record.id,
            "name": record.name,
            "root": record.root,
            "rel": record.rel,
            "repo": record.repo,
            "branch": branch,
            "mode": workspace_mode,
        },
        "task": task,
        "start": start,
        "origin": crate::server_origin(),
        "created_at": now_iso(),
        "counts": {
            "chats": chats.len(),
            "uploads": uploads.len(),
            "group_files": group_files.len(),
        },
        "excluded": [".env", "jobs.db", "checkpoints", "logs", "snapshots", "voice models", "*.db-wal", "*.db-shm"],
    });
    Ok(PackageData {
        manifest,
        chats,
        rollouts,
        uploads,
        memory,
        group_files,
        workspace_files,
        temp_dir,
    })
}

fn collect_uploads(
    harness_root: &Path,
    workspace_id: &str,
    chat_id: &str,
    out: &mut Vec<(String, PathBuf)>,
) {
    let dir = harness_root
        .join(".deep_agents")
        .join("uploads")
        .join(workspace_id)
        .join(chat_id);
    collect_files(
        &dir,
        &format!("uploads/{workspace_id}/{chat_id}"),
        out,
        &mut Vec::new(),
    );
}

fn collect_group_files(
    source: &Path,
    temp: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(temp);
    std::fs::create_dir_all(temp).map_err(|error| error.to_string())?;
    copy_group_tree(source, temp, false)?;
    let snapshot = temp.parent().map(|parent| parent.join("group-state.db"));
    if let Some(snapshot) = snapshot
        && snapshot.is_file()
    {
        let target = temp.join(".gp").join("state.db");
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let _ = std::fs::rename(&snapshot, &target);
    }
    collect_files(temp, "group", out, &mut Vec::new());
    Ok(())
}

fn copy_group_tree(source: &Path, target: &Path, in_gp: bool) -> Result<(), String> {
    if !source.is_dir() {
        return Err("project folder not found".to_string());
    }
    for entry in std::fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let dest = target.join(&name);
        if file_type.is_dir() {
            if name == "tmp" || name == ".trash" {
                continue;
            }
            std::fs::create_dir_all(&dest).map_err(|error| error.to_string())?;
            copy_group_tree(&path, &dest, in_gp || name == ".gp")?;
        } else if file_type.is_file() {
            let skip = name.ends_with("-wal")
                || name.ends_with("-shm")
                || name == ".env"
                || (in_gp && name == "state.db");
            if !skip {
                std::fs::copy(&path, &dest).map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(())
}

fn collect_files(
    source: &Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
    seen: &mut Vec<PathBuf>,
) {
    if seen.iter().any(|path| path == source) {
        return;
    }
    seen.push(source.to_path_buf());
    let Ok(entries) = std::fs::read_dir(source) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with("-wal") || name.ends_with("-shm") || name == ".env" {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(&path, &format!("{prefix}/{name}"), out, seen);
        } else if file_type.is_file() {
            out.push((format!("{prefix}/{name}"), path));
        }
    }
}

type WorkspaceTransfer = (Vec<(String, PathBuf)>, Option<String>);

fn prepare_workspace_transfer(
    source: &Path,
    temp: &Path,
    branch: &str,
) -> Result<WorkspaceTransfer, String> {
    if !source.is_dir() {
        return Ok((Vec::new(), None));
    }
    if is_git_workspace(source) {
        let _ = ensure_cloud_branch(source, branch);
        if has_git_head(source) {
            let bundle = temp.join("workspace.bundle");
            if git_output(
                source,
                &[
                    "bundle",
                    "create",
                    "--quiet",
                    bundle.to_string_lossy().as_ref(),
                    "--all",
                ],
            )
            .is_ok()
                && bundle.is_file()
                && std::fs::metadata(&bundle)
                    .map(|meta| meta.len() <= MAX_WORKSPACE_TRANSFER_BYTES)
                    .unwrap_or(false)
            {
                let patch_output = git_output(source, &["diff", "--binary", "HEAD"])?;
                if patch_output.stdout.len() as u64 <= MAX_WORKSPACE_TRANSFER_BYTES {
                    let patch = temp.join("workspace.patch");
                    std::fs::write(&patch, &patch_output.stdout)
                        .map_err(|error| format!("cannot write workspace patch: {error}"))?;
                    let untracked = temp.join("workspace-untracked.zip");
                    let untracked_ok = write_git_untracked(source, &untracked)?;
                    if untracked_ok {
                        let mut files = vec![
                            ("workspace.bundle".to_string(), bundle),
                            ("workspace.patch".to_string(), patch),
                        ];
                        if untracked.is_file()
                            && std::fs::metadata(&untracked).map(|m| m.len()).unwrap_or(0) > 0
                        {
                            files.push(("workspace-untracked.zip".to_string(), untracked));
                        }
                        return Ok((files, Some("git-bundle".to_string())));
                    }
                }
                let _ = std::fs::remove_file(&bundle);
            }
        }
    }
    let tree = temp.join("workspace-tree.zip");
    write_tree_zip(source, &tree)?;
    Ok((
        vec![("workspace-tree.zip".to_string(), tree)],
        Some("tree".to_string()),
    ))
}

fn write_git_untracked(source: &Path, target: &Path) -> Result<bool, String> {
    let output = match git_output(
        source,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ) {
        Ok(output) => output,
        Err(_) => return Ok(false),
    };
    let file = std::fs::File::create(target).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut total = 0u64;
    let mut any = false;
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let relative = String::from_utf8_lossy(raw).replace('\\', "/");
        if excluded_path(&relative) {
            continue;
        }
        let path = source.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        if !path.is_file() {
            continue;
        }
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        total += size;
        if total > MAX_WORKSPACE_TRANSFER_BYTES {
            let _ = std::fs::remove_file(target);
            return Ok(false);
        }
        zip.start_file(relative, options)
            .map_err(|error| error.to_string())?;
        let mut file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
        std::io::copy(&mut file, &mut zip).map_err(|error| error.to_string())?;
        any = true;
    }
    zip.finish().map_err(|error| error.to_string())?;
    if !any {
        let _ = std::fs::remove_file(target);
    }
    Ok(true)
}

fn write_tree_zip(source: &Path, target: &Path) -> Result<(), String> {
    let file = std::fs::File::create(target).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut total = 0u64;
    write_tree_entries(source, source, &mut zip, options, &mut total)?;
    zip.finish().map_err(|error| error.to_string())?;
    Ok(())
}

fn write_tree_entries(
    root: &Path,
    dir: &Path,
    zip: &mut zip::ZipWriter<std::fs::File>,
    options: SimpleFileOptions,
    total: &mut u64,
) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map(|value| value.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| name.clone());
        if file_type.is_dir() {
            if excluded_name(&name) {
                continue;
            }
            write_tree_entries(root, &path, zip, options, total)?;
        } else if file_type.is_file() {
            if excluded_path(&relative) {
                continue;
            }
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            *total += size;
            if *total > MAX_PACKAGE_BYTES {
                return Err("workspace snapshot is too large".to_string());
            }
            zip.start_file(relative, options)
                .map_err(|error| error.to_string())?;
            let mut file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
            std::io::copy(&mut file, zip).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn excluded_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".deep_agents"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | ".next"
            | ".nuxt"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".cache"
            | ".turbo"
            | ".gradle"
            | ".idea"
            | ".vscode"
    )
}

fn excluded_path(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    excluded_name(name) || name == ".env" || name.starts_with(".env.")
}

async fn push_package(harness_root: &Path, package: &Path) -> Result<Value, String> {
    let target = target(harness_root).ok_or_else(|| "cloud-unconfigured".to_string())?;
    if target.token.trim().is_empty() {
        return Err("Cloud token is not set. Add it in Cloud settings.".to_string());
    }
    let file = tokio::fs::File::open(package)
        .await
        .map_err(|error| format!("cannot read package: {error}"))?;
    let size = file
        .metadata()
        .await
        .map(|meta| meta.len())
        .unwrap_or_default();
    if size > MAX_PACKAGE_BYTES {
        return Err("package is too large".to_string());
    }
    let stream = tokio_util::io::ReaderStream::new(file);
    let body = reqwest::Body::wrap_stream(stream);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|error| format!("cannot build http client: {error}"))?;
    let response = client
        .post(format!("{}/api/cloud/receive", target.url))
        .header("x-api-token", &target.token)
        .header("content-type", "application/zip")
        .header("x-stark-handoff-size", size.to_string())
        .body(body)
        .send()
        .await
        .map_err(|error| format!("cloud push failed: {error}"))?;
    let status = response.status();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "cloud rejected the handoff (HTTP {}): {}",
            status.as_u16(),
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("no detail")
        ));
    }
    Ok(value.get("handoff").cloned().unwrap_or(Value::Null))
}

/// Stop the active remote run or group board for a handoff.
pub async fn stop_handoff(harness_root: &Path, id: &str) -> Result<CloudHandoff, String> {
    let handoff = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    let target = target(harness_root).ok_or_else(|| "Cloud is not configured.".to_string())?;
    if target.token.trim().is_empty() {
        return Err("Cloud token is not set.".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let (url, body) = if let Some(group_id) = handoff.group_id.as_deref() {
        (
            format!("{}/api/groups/{group_id}/stop", target.url),
            json!({}),
        )
    } else if let Some(chat_id) = handoff.chat_id.as_deref() {
        (
            format!("{}/api/abort", target.url),
            json!({"chat_id": chat_id}),
        )
    } else {
        return Err("This handoff has no chat or board to stop.".to_string());
    };
    let response = client
        .post(url)
        .header("x-api-token", &target.token)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("Could not reach the cloud: {error}"))?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let value: Value = response.json().await.unwrap_or(Value::Null);
        return Err(format!(
            "Cloud rejected the stop (HTTP {status}): {}",
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("no detail")
        ));
    }
    update_handoff(harness_root, id, |handoff| {
        handoff.remote_state = Some("stopped".to_string());
        handoff.remote_run = false;
        handoff.note = Some("Stopped on the cloud.".to_string());
        handoff.remote_checked_at = Some(now_iso());
    })
}

pub async fn retry_handoff(harness_root: &Path, id: &str) -> Result<CloudHandoff, String> {
    let handoff = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    if handoff.status == "received" {
        return Ok(handoff);
    }
    if handoff.package.trim().is_empty() {
        return Err("This handoff has no package yet; send it again.".to_string());
    }
    let package = cloud_dir(harness_root).join("out").join(&handoff.package);
    if !package.is_file() {
        return Err(format!(
            "Package {} is missing. Send the chat again to rebuild it.",
            handoff.package
        ));
    }
    if target(harness_root).is_none() {
        let updated = update_handoff(harness_root, id, |handoff| {
            handoff.status = "staged".to_string();
            handoff.note = Some("Set a cloud target in Cloud settings, then retry.".to_string());
        })?;
        return Ok(updated);
    }
    update_handoff(harness_root, id, |handoff| {
        handoff.status = "sending".to_string();
        handoff.error = None;
    })?;
    let result = match push_package(harness_root, &package).await {
        Ok(remote) => {
            let updated = update_handoff(harness_root, id, |handoff| {
                handoff.status = "sent".to_string();
                handoff.remote_id = remote.get("id").and_then(Value::as_str).map(str::to_string);
                if handoff.chat_id.is_none() {
                    handoff.chat_id = remote
                        .get("chat_id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                handoff.remote_status = remote
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(run_id) = remote.get("run_id").and_then(Value::as_str) {
                    handoff.run_id = Some(run_id.to_string());
                }
                if let Some(run_error) = remote.get("run_error").and_then(Value::as_str) {
                    handoff.run_error = Some(run_error.to_string());
                }
                handoff.error = None;
            })?;
            Ok(updated)
        }
        Err(error) => {
            let updated = update_handoff(harness_root, id, |handoff| {
                handoff.status = "failed".to_string();
                handoff.error = Some(short_error(&error));
            })?;
            Ok(updated)
        }
    };
    prune_out_packages(harness_root);
    result
}

// ---------------------------------------------------------------------------
// Receive / return
// ---------------------------------------------------------------------------

/// Refresh the local handoff records with what the receiver currently reports.
/// The remote is best-effort: a failed sync keeps the last known state and
/// returns an error for the panel, but never blocks the local board.
pub async fn sync_handoffs(harness_root: &Path) -> (Vec<CloudHandoff>, Option<String>) {
    let current = || load_handoffs(harness_root);
    let Some(target) = target(harness_root) else {
        return (current(), None);
    };
    if target.token.trim().is_empty() {
        return (current(), Some("Cloud token is not set.".to_string()));
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(error) => return (current(), Some(error.to_string())),
    };
    let response = client
        .get(format!("{}/api/cloud/handoffs?live=1", target.url))
        .header("x-api-token", &target.token)
        .send()
        .await;
    let response = match response {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            return (
                current(),
                Some(format!(
                    "Cloud rejected the status refresh (HTTP {}).",
                    response.status().as_u16()
                )),
            );
        }
        Err(_) => return (current(), Some("Cloud is unreachable.".to_string())),
    };
    let value: Value = response.json().await.unwrap_or(Value::Null);
    let Some(list) = value.get("handoffs").and_then(Value::as_array) else {
        return (
            current(),
            Some("Cloud returned no handoff list.".to_string()),
        );
    };
    let mut remote = std::collections::HashMap::new();
    for item in list {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            remote.insert(id.to_string(), item.clone());
        }
    }
    // Re-read under the handoff lock. A send may have completed while the HTTP
    // request was in flight; saving the pre-fetch snapshot would drop it.
    let _guard = handoff_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut updated = load_handoffs_unlocked(harness_root);
    let mut changed = false;
    for handoff in &mut updated {
        let key = handoff
            .remote_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&handoff.id);
        let Some(remote) = remote.get(key) else {
            continue;
        };
        let status = remote
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string);
        let state = remote
            .get("remote_state")
            .and_then(Value::as_str)
            .map(str::to_string);
        let running = remote
            .get("remote_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if handoff.chat_id.is_none()
            && let Some(chat_id) = remote.get("chat_id").and_then(Value::as_str)
        {
            handoff.chat_id = Some(chat_id.to_string());
            changed = true;
        }
        if handoff.run_id.is_none()
            && let Some(run_id) = remote.get("run_id").and_then(Value::as_str)
        {
            handoff.run_id = Some(run_id.to_string());
            changed = true;
        }
        if handoff.run_error.is_none()
            && let Some(run_error) = remote.get("run_error").and_then(Value::as_str)
        {
            handoff.run_error = Some(run_error.to_string());
            changed = true;
        }
        if handoff.remote_status != status
            || handoff.remote_state != state
            || handoff.remote_run != running
        {
            handoff.remote_status = status;
            handoff.remote_state = state;
            handoff.remote_run = running;
            handoff.remote_checked_at = Some(now_iso());
            changed = true;
        }
    }
    if changed && let Err(error) = save_handoffs_unlocked(harness_root, &updated) {
        return (updated, Some(error));
    }
    (updated, None)
}

/// Build a return package for a handoff that was received on this server.
/// The package is the same scoped shape as a normal handoff, marked with
/// `return_of`, so the sender can merge it without a special-case format.
pub async fn export_handoff(
    harness_root: &Path,
    store: &stark_store::ChatStore,
    groups: &stark_store::GroupStore,
    id: &str,
) -> Result<Vec<u8>, String> {
    let handoff = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    let request = SendRequest {
        chat_id: handoff.chat_id.clone(),
        workspace_id: handoff.workspace_id.clone(),
        group_id: handoff.group_id.clone(),
        task: None,
        branch: Some(handoff.branch.clone()),
        start: Some(false),
    };
    let job = HandoffJob {
        harness_root: harness_root.to_path_buf(),
        store: store.clone(),
        groups: groups.clone(),
        request,
        id: handoff.id.clone(),
    };
    let mut data = collect_package_data(&job).await?;
    if let Some(object) = data.manifest.as_object_mut() {
        object.insert("return_of".to_string(), json!(handoff.id));
        object.insert("return".to_string(), json!(true));
        object.insert("return_branch".to_string(), json!(handoff.branch));
    }
    let out = cloud_dir(harness_root).join("out").join(format!(
        "return-{id}-{}.zip",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(out.parent().unwrap_or(harness_root))
        .map_err(|error| error.to_string())?;
    let path = out.clone();
    tokio::task::spawn_blocking(move || write_package(data, &path))
        .await
        .map_err(|error| format!("return package worker stopped: {error}"))??;
    let bytes = std::fs::read(&out).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}

#[derive(Debug, Clone, Default)]
struct WorkspacePull {
    branch: Option<String>,
    path: Option<String>,
    note: Option<String>,
    stat: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ChatPullReport {
    inserted: usize,
    updated: usize,
    skipped: usize,
    conflicts: usize,
}

impl ChatPullReport {
    fn add(&mut self, report: stark_store::ChatMergeReport) {
        self.inserted += report.inserted;
        self.updated += report.updated;
        self.skipped += report.skipped;
        self.conflicts += report.conflicts;
    }
}

/// Bring a received handoff back to this machine.
///
/// Chats are merged by message id (or replaced when `replace` is true). A git
/// workspace is always checked out into a fresh review worktree, never into
/// the live working tree. A group board is imported paused and the previous
/// local board is moved to Trash by the normal group import path.
pub async fn pull_handoff(
    harness_root: &Path,
    store: &stark_store::ChatStore,
    groups: &stark_store::GroupStore,
    id: &str,
    replace: bool,
) -> Result<Value, String> {
    let handoff = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    let target = target(harness_root).ok_or_else(|| "Cloud is not configured.".to_string())?;
    if target.token.trim().is_empty() {
        return Err("Cloud token is not set.".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(format!("{}/api/cloud/handoffs/{id}/export", target.url))
        .header("x-api-token", &target.token)
        .send()
        .await
        .map_err(|error| format!("Could not reach the cloud: {error}"))?;
    let status = response.status();
    let bytes = response.bytes().await.unwrap_or_default();
    if !status.is_success() {
        let detail = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).chars().take(300).collect());
        return Err(format!(
            "Cloud rejected the return (HTTP {}): {detail}",
            status.as_u16()
        ));
    }
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err("The return package is larger than 256 MiB.".to_string());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_ref()))
        .map_err(|error| format!("invalid return package: {error}"))?;
    let manifest = {
        let mut entry = archive
            .by_name("manifest.json")
            .map_err(|_| "return package has no manifest".to_string())?;
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .map_err(|error| format!("cannot read return manifest: {error}"))?;
        serde_json::from_str::<Value>(&text).map_err(|_| "invalid return manifest".to_string())?
    };
    if let Some(return_of) = manifest.get("return_of").and_then(Value::as_str)
        && return_of != id
    {
        return Err("The cloud returned a different handoff.".to_string());
    }
    let registry = stark_store::WorkspaceRegistry::new(harness_root);
    let record = resolve_workspace(&registry, &handoff.workspace_id)?;
    let mut chats = ChatPullReport::default();
    for chat_id in chat_entry_ids(&mut archive)? {
        let chat = read_chat_entry(&mut archive, &chat_id)?;
        let upload_dir = extract_chat_uploads(&mut archive, harness_root, &record.id, &chat_id)?;
        let report = store
            .merge_chat_snapshot(
                &chat,
                &record.id,
                &record.path,
                upload_dir.as_deref(),
                replace,
            )
            .await
            .map_err(|error| error.to_string())?;
        chats.add(report);
        import_rollout(&mut archive, harness_root, &chat_id)?;
    }

    let mut workspace = WorkspacePull::default();
    let mut group_note = None;
    match handoff.kind.as_str() {
        "workspace" => {
            workspace = pull_workspace_package(harness_root, &record, &mut archive, &manifest)?;
        }
        "group" => {
            let group_id = handoff
                .group_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| "This handoff has no group id.".to_string())?;
            let detail = groups.detail(group_id, 1).await?;
            let status = detail
                .get("project")
                .and_then(|project| project.get("status"))
                .and_then(Value::as_str)
                .or_else(|| detail.get("status").and_then(Value::as_str))
                .unwrap_or("");
            if matches!(status, "running" | "planning") {
                return Err(
                    "Stop the local board before bringing the cloud board back.".to_string()
                );
            }
            if record.path.trim().is_empty() {
                return Err("This group has no local work folder.".to_string());
            }
            // Return the board and the work it produced together. The board is
            // rebased onto the returned review worktree so its items point at
            // the files the cloud actually changed.
            workspace = pull_workspace_package(harness_root, &record, &mut archive, &manifest)?;
            let group_workspace = workspace
                .path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
                .unwrap_or(&record.path)
                .to_string();
            let temp = tmp_dir(harness_root, &format!("return-{id}-group"));
            let _ = std::fs::remove_dir_all(&temp);
            std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
            extract_group(&mut archive, &temp)?;
            let result = groups
                .import_folder(group_id, &temp, &group_workspace, false, true)
                .await;
            let _ = std::fs::remove_dir_all(&temp);
            result.map_err(|error| format!("Could not import the cloud board: {error}"))?;
            group_note = Some(
                "Board returned on the review worktree. The previous local board is in Trash."
                    .to_string(),
            );
        }
        _ => {}
    }

    let returned_at = now_iso();
    let note = group_note
        .or_else(|| workspace.note.clone())
        .unwrap_or_else(|| {
            format!(
                "Returned {} chat(s): {} new, {} skipped, {} conflict(s).",
                chats.inserted + chats.skipped + chats.conflicts,
                chats.inserted,
                chats.skipped,
                chats.conflicts
            )
        });
    let return_branch = workspace.branch.clone();
    let return_path = workspace.path.clone();
    let pulled_at = returned_at.clone();
    let updated = update_handoff(harness_root, id, |handoff| {
        handoff.pulled_at = Some(pulled_at.clone());
        handoff.return_branch = return_branch.clone();
        handoff.return_path = return_path.clone();
        handoff.return_note = Some(note.clone());
        handoff.return_stat = workspace.stat.clone();
        handoff.remote_state = Some("returned".to_string());
        handoff.remote_run = false;
        handoff.remote_checked_at = Some(returned_at.clone());
    })?;
    Ok(json!({
        "handoff": updated,
        "summary": note,
        "branch": workspace.branch,
        "path": workspace.path,
        "chats": {
            "inserted": chats.inserted,
            "updated": chats.updated,
            "skipped": chats.skipped,
            "conflicts": chats.conflicts,
        }
    }))
}

fn pull_workspace_package(
    harness_root: &Path,
    record: &stark_store::WorkspaceRecord,
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    manifest: &Value,
) -> Result<WorkspacePull, String> {
    if record.path.trim().is_empty() {
        return Err("This handoff has no work folder to bring back.".to_string());
    }
    let workspace = PathBuf::from(&record.path);
    let branch = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("branch"))
        .and_then(Value::as_str)
        .filter(|branch| !branch.is_empty())
        .unwrap_or("HEAD")
        .to_string();
    let bundle = read_entry_bytes(archive, "workspace.bundle");
    let tree = read_entry_bytes(archive, "workspace-tree.zip");
    let patch = read_entry_bytes(archive, "workspace.patch");
    let untracked = read_entry_bytes(archive, "workspace-untracked.zip");
    if let Some(bundle) = bundle {
        let repo = stark_core::worktree::detect_repo(&workspace)
            .map_err(|error| format!("The work folder is not a git repository: {error}"))?;
        let short = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let temp = tmp_dir(
            harness_root,
            &format!("return-{}-{short}", slugify(&record.name)),
        );
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let bundle_path = temp.join("workspace.bundle");
        std::fs::write(&bundle_path, bundle).map_err(|error| error.to_string())?;
        let return_branch = format!("cloud/return-{}-{short}", slugify(&record.name));
        stark_store::validate_branch_name(&return_branch)
            .map_err(|error| format!("invalid return branch: {error}"))?;
        git(
            &repo.root,
            &[
                "fetch",
                "--force",
                bundle_path.to_string_lossy().as_ref(),
                &format!("{branch}:refs/heads/{return_branch}"),
            ],
        )
        .map_err(|error| format!("Could not import the cloud branch: {error}"))?;
        let repo_name = repo
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("repo");
        let worktree = harness_root
            .join(".deep_agents")
            .join("worktrees")
            .join(format!("{repo_name}-cloud-{short}"));
        if let Some(parent) = worktree.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        git(
            &repo.root,
            &[
                "worktree",
                "add",
                "--force",
                worktree.to_string_lossy().as_ref(),
                &return_branch,
            ],
        )
        .map_err(|error| format!("Could not create the review worktree: {error}"))?;
        let mut warnings = Vec::new();
        if let Some(patch) = patch.filter(|patch| !patch.is_empty()) {
            let patch_path = temp.join("workspace.patch");
            std::fs::write(&patch_path, patch).map_err(|error| error.to_string())?;
            if git(
                &worktree,
                &["apply", "--binary", patch_path.to_string_lossy().as_ref()],
            )
            .is_err()
            {
                warnings.push(
                    "The cloud patch did not apply cleanly; the branch is checked out without it."
                        .to_string(),
                );
            }
        }
        if let Some(untracked) = untracked {
            extract_zip_bytes(&untracked, &worktree)?;
        }
        let stat = git(&worktree, &["status", "--short"])
            .ok()
            .filter(|text| !text.trim().is_empty())
            .map(|text| text.chars().take(600).collect::<String>());
        let _ = std::fs::remove_dir_all(&temp);
        let mut note = format!("Returned branch {return_branch}.");
        if !warnings.is_empty() {
            note.push(' ');
            note.push_str(&warnings.join(" "));
        }
        return Ok(WorkspacePull {
            branch: Some(return_branch),
            path: Some(worktree.to_string_lossy().to_string()),
            note: Some(note),
            stat,
        });
    }
    if let Some(tree) = tree {
        let target = harness_root
            .join(".deep_agents")
            .join("returns")
            .join(format!(
                "{}-{}",
                slugify(&record.name),
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
        std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
        extract_zip_bytes(&tree, &target)?;
        return Ok(WorkspacePull {
            branch: None,
            path: Some(target.to_string_lossy().to_string()),
            note: Some(format!(
                "Returned a folder snapshot at {}.",
                target.display()
            )),
            stat: None,
        });
    }
    Err("The cloud return has no workspace payload.".to_string())
}

/// Merge a returned workspace branch into the live working tree. This is the
/// only operation that intentionally changes the live checkout, so it refuses
/// a dirty tree and leaves conflict resolution to the user.
pub fn apply_handoff_return(harness_root: &Path, id: &str) -> Result<Value, String> {
    let handoff = load_handoffs(harness_root)
        .into_iter()
        .find(|handoff| handoff.id == id)
        .ok_or_else(|| format!("unknown handoff '{id}'"))?;
    let branch = handoff
        .return_branch
        .as_deref()
        .filter(|branch| !branch.trim().is_empty())
        .ok_or_else(|| "This return has no branch to merge.".to_string())?;
    let return_path = handoff
        .return_path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| "This return has no worktree path.".to_string())?;
    let registry = stark_store::WorkspaceRegistry::new(harness_root);
    let record = resolve_workspace(&registry, &handoff.workspace_id)?;
    if record.path.trim().is_empty() {
        return Err("This handoff has no live work folder.".to_string());
    }
    let repo = stark_core::worktree::detect_repo(Path::new(&record.path))
        .map_err(|error| format!("The live work folder is not a git repository: {error}"))?;
    let status = git(&repo.root, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        return Err(
            "The live working tree has uncommitted changes. Commit or stash them before merging the cloud return."
                .to_string(),
        );
    }
    // Fold the patch/untracked files from the return worktree into its branch
    // before merging. A commit is created only when there is something to add.
    let _ = git(Path::new(return_path), &["add", "-A"]);
    let commit = git(
        Path::new(return_path),
        &[
            "-c",
            "user.name=Stark",
            "-c",
            "user.email=cloud@stark.local",
            "commit",
            "-m",
            &format!("Cloud return {id}"),
        ],
    );
    if let Err(error) = commit
        && !error.contains("nothing to commit")
        && !error.contains("no changes added")
    {
        return Err(format!("Could not commit the returned work: {error}"));
    }
    if let Err(error) = git(
        &repo.root,
        &[
            "-c",
            "user.name=Stark",
            "-c",
            "user.email=cloud@stark.local",
            "merge",
            "--no-ff",
            branch,
            "-m",
            &format!("Merge cloud return {id}"),
        ],
    ) {
        return Err(format!(
            "Could not merge {branch} into the live tree: {error}. The return worktree is still available."
        ));
    }
    let note = format!("Merged {branch} into the live working tree.");
    let updated = update_handoff(harness_root, id, |handoff| {
        handoff.return_note = Some(note.clone());
    })?;
    Ok(json!({ "handoff": updated, "summary": note }))
}

pub async fn receive_package(
    harness_root: &Path,
    store: &stark_store::ChatStore,
    groups: &stark_store::GroupStore,
    bytes: &[u8],
    force: bool,
) -> Result<ReceiveResult, String> {
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(format!(
            "package too large ({} MiB max)",
            MAX_PACKAGE_BYTES / (1024 * 1024)
        ));
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("invalid package: {error}"))?;
    let manifest: Value = {
        let mut entry = archive
            .by_name("manifest.json")
            .map_err(|_| "package has no manifest".to_string())?;
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .map_err(|error| format!("cannot read manifest: {error}"))?;
        serde_json::from_str(&text).map_err(|_| "invalid manifest".to_string())?
    };
    let format = manifest.get("format").and_then(Value::as_u64).unwrap_or(1);
    if !(1..=HANDOFF_FORMAT as u64).contains(&format) {
        return Err("unsupported handoff format".to_string());
    }
    let kind = manifest
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(
            if manifest.get("chat_id").and_then(Value::as_str).is_some() {
                "chat"
            } else {
                "workspace"
            },
        )
        .to_string();
    if !matches!(kind.as_str(), "chat" | "workspace" | "group") {
        return Err(format!("unsupported handoff kind '{kind}'"));
    }
    let workspace_manifest = manifest.get("workspace").cloned().unwrap_or(Value::Null);
    let workspace_id = workspace_manifest
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| "handoff has no workspace id".to_string())?;
    stark_store::validate_workspace_id(workspace_id)
        .map_err(|error| format!("invalid workspace id in handoff: {error}"))?;
    let branch = workspace_manifest
        .get("branch")
        .and_then(Value::as_str)
        .filter(|branch| !branch.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "cloud/import".to_string());
    stark_store::validate_branch_name(&branch)
        .map_err(|error| format!("invalid branch in handoff: {error}"))?;
    let task = manifest
        .get("task")
        .and_then(Value::as_str)
        .map(str::to_string);
    let start = manifest
        .get("start")
        .and_then(Value::as_bool)
        .unwrap_or(task.is_some());
    let handoff_id = manifest
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "handoff-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            )
        });

    if !force {
        let _guard = handoff_lock().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = load_handoffs_unlocked(harness_root)
            .into_iter()
            .find(|handoff| handoff.id == handoff_id && handoff.status == "received")
        {
            return Ok(ReceiveResult {
                handoff: existing,
                task,
                start,
            });
        }
    }

    let registry = stark_store::WorkspaceRegistry::new(harness_root);
    let _ = registry.ensure_canonical_projects();
    let canonical_id = stark_store::canonical_workspace_id(workspace_id);
    let record = if let Some(existing) = registry.get(&canonical_id) {
        existing
    } else {
        let name = workspace_manifest
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Cloud project");
        let name = if stark_store::validate_workspace_id(name).is_ok() {
            name.trim()
        } else {
            "Cloud project"
        };
        let rel = workspace_manifest
            .get("rel")
            .and_then(Value::as_str)
            .filter(|rel| !rel.is_empty());
        let root = stark_store::projects_root();
        let path = match rel {
            Some(rel) => {
                let relative = stark_store::safe_relative_path(rel)
                    .ok_or_else(|| format!("unsafe workspace path in handoff: {rel}"))?;
                root.join(relative).to_string_lossy().to_string()
            }
            None => root.join(name).to_string_lossy().to_string(),
        };
        let stored = stark_store::WorkspaceRecord {
            id: canonical_id.clone(),
            name: name.to_string(),
            path: path.clone(),
            root: workspace_manifest
                .get("root")
                .and_then(Value::as_str)
                .map(str::to_string),
            rel: rel.map(str::to_string),
            repo: workspace_manifest
                .get("repo")
                .and_then(Value::as_str)
                .map(str::to_string),
            branch: None,
            agent_key: workspace_manifest
                .get("agentKey")
                .and_then(Value::as_str)
                .map(str::to_string),
            added_at: now_iso(),
        };
        registry.upsert_record(stored)?
    };

    let workspace_path = PathBuf::from(&record.path);
    if !record.path.is_empty() && record.id != stark_store::HARNESS_WORKSPACE_ID {
        apply_workspace_transfer(&mut archive, harness_root, &workspace_path, &branch)?;
        if !workspace_path.is_dir()
            && let Some(repo) = record.repo.as_deref().filter(|repo| !repo.is_empty())
        {
            stark_store::validate_repo_url(repo)
                .map_err(|error| format!("invalid repository in handoff: {error}"))?;
            clone_repo(repo, &workspace_path)?;
        }
        let _ = ensure_cloud_branch(&workspace_path, &branch);
    }

    let mut imported_chats = 0usize;
    let chat_ids = chat_entry_ids(&mut archive)?;
    for chat_id in &chat_ids {
        let chat = read_chat_entry(&mut archive, chat_id)?;
        if !force
            && store
                .get_chat(chat_id)
                .await
                .map_err(|error| error.to_string())?
                .is_some()
        {
            continue;
        }
        let upload_dir = extract_chat_uploads(&mut archive, harness_root, workspace_id, chat_id)?;
        store
            .import_chat_snapshot(&chat, &record.id, &record.path, upload_dir.as_deref())
            .await
            .map_err(|error| error.to_string())?;
        import_rollout(&mut archive, harness_root, chat_id)?;
        imported_chats += 1;
    }
    if format == 1
        && let Some(bytes) = read_entry_bytes(&mut archive, "chat.json")
    {
        let mut chat: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid chat snapshot".to_string())?;
        let chat_id = chat
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                manifest
                    .get("chat_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if let Some(chat_id) = chat_id {
            if chat.get("id").and_then(Value::as_str).is_none() {
                chat["id"] = Value::String(chat_id.clone());
            }
            if !force
                && store
                    .get_chat(&chat_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .is_some()
            {
                // Existing remote chat: keep its newer messages.
            } else {
                store
                    .import_chat_snapshot(&chat, &record.id, &record.path, None)
                    .await
                    .map_err(|error| error.to_string())?;
                import_rollout(&mut archive, harness_root, &chat_id)?;
                imported_chats += 1;
            }
        }
    }

    if kind == "group" {
        let group_id = manifest
            .get("group_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| "group handoff has no group_id".to_string())?;
        let temp = tmp_dir(harness_root, &format!("receive-{handoff_id}"));
        let _ = tokio::fs::remove_dir_all(&temp).await;
        tokio::fs::create_dir_all(&temp)
            .await
            .map_err(|error| error.to_string())?;
        extract_group(&mut archive, &temp)?;
        let result = groups
            .import_folder(group_id, &temp, &record.path, start, force)
            .await;
        let _ = tokio::fs::remove_dir_all(&temp).await;
        result?;
    }

    if let Ok(mut entry) = archive.by_name("memory.md") {
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
            let target = harness_root
                .join(".deep_agents")
                .join("memory")
                .join(&record.id)
                .join("MEMORY.md");
            if force || !target.is_file() {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&target, bytes);
            }
        }
    }

    let handoff = CloudHandoff {
        id: handoff_id,
        kind: kind.clone(),
        title: manifest
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Cloud handoff")
            .to_string(),
        chat_id: manifest
            .get("chat_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        group_id: manifest
            .get("group_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        workspace_id: record.id.clone(),
        workspace_rel: record.rel.clone(),
        repo: record.repo.clone(),
        branch,
        task: task.clone(),
        status: "received".to_string(),
        origin: manifest
            .get("origin")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "unknown".to_string()),
        package: String::new(),
        error: None,
        note: Some(if imported_chats > 0 {
            format!("Imported {imported_chats} chat(s).")
        } else {
            "Handoff already present; kept the existing chat state.".to_string()
        }),
        remote_id: None,
        remote_status: None,
        run_id: None,
        run_error: None,
        chats: imported_chats,
        start,
        workspace_mode: workspace_manifest
            .get("mode")
            .and_then(Value::as_str)
            .map(str::to_string),
        local_paused: false,
        remote_state: None,
        remote_run: false,
        remote_checked_at: None,
        pulled_at: None,
        return_branch: None,
        return_path: None,
        return_note: None,
        return_stat: None,
        created_at: manifest
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(now_iso),
        updated_at: now_iso(),
    };
    upsert_handoff(harness_root, handoff.clone())?;
    Ok(ReceiveResult {
        handoff,
        task,
        start,
    })
}

fn chat_entry_ids(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    for index in 0..archive.len() {
        let name = {
            let entry = archive
                .by_index(index)
                .map_err(|error| format!("invalid package entry: {error}"))?;
            entry
                .name()
                .map(|name| name.to_string())
                .unwrap_or_default()
        };
        if let Some(rest) = name.strip_prefix("chats/")
            && let Some(id) = rest.strip_suffix(".json")
            && !id.is_empty()
            && !id.contains('/')
            && !ids.iter().any(|existing| existing == id)
        {
            validate_chat_id_cloud(id)?;
            ids.push(id.to_string());
        }
    }
    Ok(ids)
}

fn read_chat_entry(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    chat_id: &str,
) -> Result<Value, String> {
    let mut entry = archive
        .by_name(&format!("chats/{chat_id}.json"))
        .map_err(|_| format!("package is missing chats/{chat_id}.json"))?;
    let mut text = String::new();
    entry
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read chat {chat_id}: {error}"))?;
    serde_json::from_str(&text).map_err(|_| format!("invalid chat snapshot {chat_id}"))
}

fn import_rollout(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    harness_root: &Path,
    chat_id: &str,
) -> Result<(), String> {
    if stark_store::rollout::find_rollout(harness_root, chat_id).is_some() {
        return Ok(());
    }
    let Ok(mut entry) = archive.by_name(&format!("rollouts/{chat_id}.jsonl")) else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read rollout {chat_id}: {error}"))?;
    if bytes.is_empty()
        || stark_store::rollout::parse_rollout_text(&String::from_utf8_lossy(&bytes)).is_empty()
    {
        return Ok(());
    }
    let target = stark_store::rollout::new_rollout_path(harness_root, chat_id);
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&target, bytes).map_err(|error| format!("cannot write rollout: {error}"))?;
    Ok(())
}

fn extract_chat_uploads(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    harness_root: &Path,
    workspace_id: &str,
    chat_id: &str,
) -> Result<Option<PathBuf>, String> {
    let canonical_id = stark_store::canonical_workspace_id(workspace_id);
    let mut prefixes = vec![format!("uploads/{canonical_id}/{chat_id}/")];
    if canonical_id != workspace_id {
        prefixes.push(format!("uploads/{workspace_id}/{chat_id}/"));
    }
    let target = harness_root
        .join(".deep_agents")
        .join("uploads")
        .join(&canonical_id)
        .join(chat_id);
    let mut wrote = false;
    for index in 0..archive.len() {
        let (name, mut entry) = match archive.by_index(index) {
            Ok(entry) => {
                let name = entry
                    .name()
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                (name, entry)
            }
            Err(_) => continue,
        };
        let Some(rest) = prefixes
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix.as_str()))
        else {
            continue;
        };
        if rest.is_empty()
            || rest.contains('/')
            || rest.contains('\\')
            || rest == ".."
            || rest == "."
        {
            continue;
        }
        std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read upload {rest}: {error}"))?;
        std::fs::write(target.join(rest), bytes)
            .map_err(|error| format!("cannot write upload {rest}: {error}"))?;
        wrote = true;
    }
    Ok(wrote.then_some(target))
}

fn extract_group(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    target: &Path,
) -> Result<(), String> {
    let mut wrote = false;
    for index in 0..archive.len() {
        let (name, mut entry) = match archive.by_index(index) {
            Ok(entry) => {
                let name = entry
                    .name()
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                (name, entry)
            }
            Err(_) => continue,
        };
        let Some(rest) = name.strip_prefix("group/") else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let relative =
            safe_relative(rest).ok_or_else(|| format!("unsafe group entry in package: {name}"))?;
        let dest = target.join(relative);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read group entry {name}: {error}"))?;
        std::fs::write(&dest, bytes)
            .map_err(|error| format!("cannot write group entry: {error}"))?;
        wrote = true;
    }
    if !wrote {
        return Err("package has no group project folder".to_string());
    }
    Ok(())
}

fn apply_workspace_transfer(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    harness_root: &Path,
    workspace_path: &Path,
    branch: &str,
) -> Result<(), String> {
    let has_bundle = archive.by_name("workspace.bundle").is_ok();
    let has_tree = archive.by_name("workspace-tree.zip").is_ok();
    if workspace_path.exists()
        && std::fs::read_dir(workspace_path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true)
    {
        return Ok(());
    }
    if has_bundle {
        let temp = tmp_dir(
            harness_root,
            &format!("workspace-{}", uuid::Uuid::new_v4().simple()),
        );
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
        let bundle = temp.join("workspace.bundle");
        {
            let mut entry = archive
                .by_name("workspace.bundle")
                .map_err(|_| "package is missing workspace.bundle".to_string())?;
            let mut file = std::fs::File::create(&bundle).map_err(|error| error.to_string())?;
            std::io::copy(&mut entry, &mut file).map_err(|error| error.to_string())?;
        }
        let patch = read_entry_bytes(archive, "workspace.patch");
        let untracked = read_entry_bytes(archive, "workspace-untracked.zip");
        let result = clone_bundle(
            &bundle,
            workspace_path,
            branch,
            patch.as_deref(),
            untracked.as_deref(),
        );
        let _ = std::fs::remove_dir_all(&temp);
        return result;
    }
    if has_tree {
        if let Some(parent) = workspace_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut entry = archive
            .by_name("workspace-tree.zip")
            .map_err(|_| "package is missing workspace-tree.zip".to_string())?;
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        extract_zip_bytes(&bytes, workspace_path)?;
        return Ok(());
    }
    Ok(())
}

fn read_entry_bytes(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    name: &str,
) -> Option<Vec<u8>> {
    let mut entry = archive.by_name(name).ok()?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn validate_chat_id_cloud(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(format!("invalid chat id in handoff: {value}"));
    }
    Ok(())
}

fn safe_relative(value: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for part in value.replace('\\', "/").split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return None;
        }
        path.push(part);
    }
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

fn extract_zip_bytes(bytes: &[u8], target: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("invalid workspace snapshot: {error}"))?;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("invalid workspace entry: {error}"))?;
        let name = entry
            .name()
            .map(|name| name.to_string())
            .unwrap_or_default();
        let Some(relative) = safe_relative(&name) else {
            continue;
        };
        let dest = target.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&dest).map_err(|error| error.to_string())?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut file = std::fs::File::create(&dest).map_err(|error| error.to_string())?;
        std::io::copy(&mut entry, &mut file).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn clone_repo(repo: &str, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut command = std::process::Command::new("git");
    command
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--")
        .arg(repo)
        .arg(path);
    stark_sandbox::secrets::scrub_command(&mut command);
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output = command
        .output()
        .map_err(|error| format!("git clone failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot clone {}: {}",
            repo,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn clone_bundle(
    bundle: &Path,
    target: &Path,
    branch: &str,
    patch: Option<&[u8]>,
    untracked: Option<&[u8]>,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "workspace path has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temp = parent.join(format!(
        ".stark-cloud-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let _ = std::fs::remove_dir_all(&temp);
    let mut command = std::process::Command::new("git");
    command
        .arg("clone")
        .arg("--quiet")
        .arg("--")
        .arg(bundle)
        .arg(&temp);
    stark_sandbox::secrets::scrub_command(&mut command);
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output = command
        .output()
        .map_err(|error| format!("git clone failed: {error}"))?;
    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&temp);
        return Err(format!(
            "cannot import workspace bundle: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let _ = git(&temp, &["checkout", "--quiet", branch]);
    if let Some(patch) = patch.filter(|patch| !patch.is_empty()) {
        let patch_path = temp.join(".stark-cloud.patch");
        std::fs::write(&patch_path, patch).map_err(|error| error.to_string())?;
        let applied = std::process::Command::new("git")
            .arg("-C")
            .arg(&temp)
            .arg("apply")
            .arg("--binary")
            .arg(&patch_path)
            .output()
            .map_err(|error| format!("cannot apply workspace patch: {error}"))?;
        let _ = std::fs::remove_file(&patch_path);
        if !applied.status.success() {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(format!(
                "cannot apply workspace changes: {}",
                String::from_utf8_lossy(&applied.stderr).trim()
            ));
        }
    }
    if let Some(untracked) = untracked {
        extract_zip_bytes(untracked, &temp)?;
    }
    if target.exists() {
        move_dir_contents(&temp, target)?;
        let _ = std::fs::remove_dir_all(&temp);
    } else {
        std::fs::rename(&temp, target)
            .map_err(|error| format!("cannot move imported workspace into place: {error}"))?;
    }
    let _ = ensure_cloud_branch(target, branch);
    Ok(())
}

fn move_dir_contents(source: &Path, target: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target).map_err(|error| error.to_string())?;
    for entry in std::fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let dest = target.join(entry.file_name());
        if dest.exists() {
            if dest.is_dir() {
                move_dir_contents(&entry.path(), &dest)?;
            }
            continue;
        }
        std::fs::rename(entry.path(), &dest).map_err(|error| {
            format!(
                "cannot move imported file {}: {error}",
                entry.path().display()
            )
        })?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_branch_are_safe() {
        assert_eq!(slugify("Fix login crash!!"), "fix-login-crash");
        assert_eq!(slugify(""), "chat");
        let branch = cloud_branch("Fix login crash", Some("chat-abcdef123456"));
        assert!(branch.starts_with("cloud/fix-login-crash-"));
        assert!(!branch.contains(' '));
    }

    #[test]
    fn non_git_workspace_skips_branch() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!ensure_cloud_branch(dir.path(), "cloud/test-123456").unwrap());
    }

    #[test]
    fn handoff_store_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let handoff = CloudHandoff {
            id: "handoff-test".to_string(),
            kind: "chat".to_string(),
            title: "Test".to_string(),
            chat_id: Some("chat-abc".to_string()),
            group_id: None,
            workspace_id: "ws-1".to_string(),
            workspace_rel: Some("demo".to_string()),
            repo: None,
            branch: "cloud/demo-abc".to_string(),
            task: None,
            status: "staged".to_string(),
            origin: "local".to_string(),
            package: "handoff-test.zip".to_string(),
            error: None,
            note: None,
            remote_id: None,
            remote_status: None,
            run_id: None,
            run_error: None,
            chats: 1,
            start: false,
            workspace_mode: None,
            local_paused: false,
            remote_state: None,
            remote_run: false,
            remote_checked_at: None,
            pulled_at: None,
            return_branch: None,
            return_path: None,
            return_note: None,
            return_stat: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        upsert_handoff(dir.path(), handoff).unwrap();
        let loaded = load_handoffs(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].branch, "cloud/demo-abc");
        assert_eq!(loaded[0].kind, "chat");
    }

    #[test]
    fn outbox_keeps_only_the_newest_dozen_packages() {
        let dir = tempfile::tempdir().unwrap();
        let out = cloud_dir(dir.path()).join("out");
        std::fs::create_dir_all(&out).unwrap();
        for index in 0..15 {
            std::fs::write(out.join(format!("handoff-{index}.zip")), b"zip").unwrap();
        }
        prune_out_packages(dir.path());
        let count = std::fs::read_dir(&out).unwrap().flatten().count();
        assert_eq!(count, MAX_OUT_PACKAGES);
    }

    #[test]
    fn cloud_config_roundtrips_and_hides_token() {
        let dir = tempfile::tempdir().unwrap();
        let report =
            save_config(dir.path(), "http://127.0.0.1:8123/", Some("secret"), false).unwrap();
        assert_eq!(report["configured"], true);
        assert_eq!(report["cloud_host"], "127.0.0.1:8123");
        assert_eq!(report["has_token"], true);
        assert!(!report.to_string().contains("secret"));
        let info = connect_info(dir.path()).unwrap();
        assert_eq!(info["host"], "127.0.0.1");
        assert_eq!(info["port"], 8123);
        assert_eq!(info["token"], "secret");
    }

    #[tokio::test]
    async fn harness_workspace_handoff_is_chat_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let created = store
            .create_chat("ws-harness", "", "General chat", "test-model")
            .await
            .unwrap();
        let chat_id = created["id"].as_str().unwrap().to_string();
        store
            .add_message(&chat_id, "user", "hi", None)
            .await
            .unwrap();
        let groups = stark_store::GroupStore::new(dir.path().join(".deep_agents/groups"));
        let handoff = begin_handoff(
            dir.path(),
            &store,
            &groups,
            SendRequest {
                chat_id: Some(chat_id.clone()),
                workspace_id: "ws-harness".to_string(),
                group_id: None,
                task: None,
                branch: None,
                start: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(handoff.workspace_id, stark_store::HARNESS_WORKSPACE_ID);
        assert!(handoff.workspace_rel.is_none());
        assert!(handoff.branch.starts_with("cloud/general-chat-"));
        let mut waited = 0;
        loop {
            let latest = load_handoffs(dir.path())
                .into_iter()
                .find(|item| item.id == handoff.id)
                .unwrap();
            if latest.status != "queued" && latest.status != "packaging" {
                assert_eq!(latest.status, "staged");
                let package = cloud_dir(dir.path()).join("out").join(&latest.package);
                assert!(package.is_file());
                let _bytes = std::fs::read(&package).unwrap();
                let store_b = stark_store::ChatStore::open(dir.path()).await.unwrap();
                assert!(store_b.get_chat(&chat_id).await.unwrap().is_some());
                break;
            }
            waited += 1;
            assert!(waited < 200, "package did not finish");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }
}
