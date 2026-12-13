//! Artifacts — a port of upstream `packages/core/src/artifact.ts`
//! (local + Console providers) and `tool/plugin/artifact.ts`.
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/plugin/provider/opencode-artifacts.ts):
//! - Directory publishing confines reads to the workspace (with a
//!   broker approval prompt outside it) instead of upstream's
//!   per-file permission assertions; symlink refusal and the
//!   25 MiB/file + 100 MiB total caps are unchanged.
//! - `artifact.updated` events are not published (no bus consumer;
//!   tool descriptions render per call).
//! - Console publishing requires an active Console credential
//!   (device oauth or key); the slug mapping persists in the
//!   artifact's manifest sidecar (`consoleSlug`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use stark_store::{ArtifactRecord, ChatStore};

use crate::{ToolContext, ToolOutcome};

pub const LOCAL_PROVIDER_ID: &str = "local";
pub const CONSOLE_PROVIDER_ID: &str = "console";
const PROJECT_ID: &str = "local";
const MANIFEST_FILE: &str = "artifact.json";
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
const INLINE_FILE_LIMIT: usize = 64 * 1024;
const INLINE_TOTAL_LIMIT: usize = 256 * 1024;

pub fn enabled() -> bool {
    stark_config::flags::enabled("artifacts")
}

#[derive(Debug, Clone)]
pub enum ArtifactError {
    Disabled,
    NotFound(String),
    ProviderNotFound(String),
    Invalid { reason: String, field: String },
    Provider(String),
}

impl ArtifactError {
    fn invalid(reason: impl Into<String>, field: &str) -> Self {
        Self::Invalid {
            reason: reason.into(),
            field: field.to_string(),
        }
    }
    pub fn message(&self) -> String {
        match self {
            Self::Disabled => "Artifacts are disabled".to_string(),
            Self::NotFound(id) => format!("artifact not found: {id}"),
            Self::ProviderNotFound(id) => format!("provider not found: {id}"),
            Self::Invalid { reason, .. } => reason.clone(),
            Self::Provider(message) => message.clone(),
        }
    }
    /// `(http_status, _tag)` for route mapping (upstream handlers map
    /// Disabled→Forbidden, Invalid→InvalidRequest, Provider→503).
    pub fn http(&self) -> (u16, &'static str) {
        match self {
            Self::Disabled => (403, "ForbiddenError"),
            Self::NotFound(_) | Self::ProviderNotFound(_) => (404, "NotFoundError"),
            Self::Invalid { .. } => (400, "InvalidRequestError"),
            Self::Provider(_) => (503, "ServiceUnavailableError"),
        }
    }
}

fn require_enabled() -> Result<(), ArtifactError> {
    if enabled() {
        Ok(())
    } else {
        Err(ArtifactError::Disabled)
    }
}

pub fn providers() -> Vec<Value> {
    let mut out = vec![json!({
        "id": LOCAL_PROVIDER_ID,
        "name": "Local",
        "capabilities": ["static"],
        "audiences": ["local"],
        "defaultAudience": "local",
        "default": true,
    })];
    // The Console provider registers only while a Console credential
    // could publish (upstream syncs it with the connection) — Stark
    // advertises it unconditionally and refuses at publish time
    // with upstream's not-connected text (documented divergence).
    out.push(json!({
        "id": CONSOLE_PROVIDER_ID,
        "name": "OpenCode Console",
        "capabilities": ["static"],
        "audiences": ["private"],
        "defaultAudience": "private",
    }));
    out
}

/// The create-tool description rendered from live providers
/// (upstream `renderCreateDescription`, local provider only).
pub fn create_description() -> String {
    [
        "Publish a new artifact to the default artifact provider or a named override.".to_string(),
        "Default provider (local [static; local]): Artifacts are served as HTML by this Stark server under a path of its own, so link assets relatively (./app.js, Vite's base: './'). Only people who can reach this server can open them.".to_string(),
        "Without artifact.json, every file is served as is. With it, only the assets folder is public: {\"assets\": \"dist\", \"spa\": true, \"server\": \"server.js\", \"bindings\": [{\"name\": \"DB\", \"kind\": \"sqlite\" | \"kv\" | \"blob\", \"migrations\": [\"migrations\"]}], \"crons\": [{\"schedule\": \"0 * * * *\", \"path\": \"/tasks/hourly\"}]}. Every key is optional, but name assets, server, or both, and keep them, migrations and artifact.json apart. A provider refuses what its capabilities lack.".to_string(),
    ]
    .join("\n")
}

fn new_id() -> String {
    let now = chrono::Utc::now().timestamp_millis();
    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
    format!("art_{now:x}{rand:06x}")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn view_url(id: &str) -> String {
    format!("/api/experimental/artifacts/{id}/view/")
}

fn item_dir(harness_root: &Path, id: &str) -> PathBuf {
    harness_root.join(".deep_agents").join("artifacts").join(id)
}

pub fn info_json(record: &ArtifactRecord) -> Value {
    let mut info = json!({
        "id": record.id,
        "provider": record.provider,
        "title": record.title,
        "entry": record.entry,
        "url": record.url,
        "time": {"created": record.time_created, "updated": record.time_updated},
    });
    if let Some(session_id) = &record.session_id {
        info["sessionID"] = json!(session_id);
    }
    if let Some(visibility) = &record.visibility {
        info["visibility"] = json!(visibility);
    }
    info
}

fn normalize_path(raw: &str) -> Result<String, ArtifactError> {
    let trimmed = raw.replace('\\', "/");
    let trimmed = trimmed.trim_start_matches("./");
    let trimmed = trimmed.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(ArtifactError::invalid(
            format!("Invalid artifact file path: {raw:?}"),
            "files",
        ));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(ArtifactError::invalid(
            format!("Artifact file path must stay relative: {raw:?}"),
            "files",
        ));
    }
    Ok(segments.join("/"))
}

fn normalize_files(
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>, ArtifactError> {
    if files.is_empty() {
        return Err(ArtifactError::invalid(
            "Artifact must include at least one file",
            "files",
        ));
    }
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (raw_path, content) in files {
        out.insert(normalize_path(raw_path)?, content.clone());
    }
    Ok(out)
}

struct ManifestDecl {
    assets: Option<String>,
    server: Option<String>,
    spa: bool,
    bindings: Vec<Value>,
    crons: Vec<Value>,
}

fn read_manifest(raw: &[u8]) -> Result<ManifestDecl, ArtifactError> {
    let text = String::from_utf8_lossy(raw);
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        ArtifactError::invalid(format!("Invalid artifact.json: {error}"), "files")
    })?;
    let Some(object) = value.as_object() else {
        return Err(ArtifactError::invalid(
            "Invalid artifact.json: expected an object",
            "files",
        ));
    };
    let opt_path = |key: &str| -> Result<Option<String>, ArtifactError> {
        match object.get(key) {
            Some(Value::String(text)) => Ok(Some(normalize_path(text)?)),
            Some(_) => Err(ArtifactError::invalid(
                format!("Invalid artifact.json: {key} must be a string path"),
                "files",
            )),
            None => Ok(None),
        }
    };
    Ok(ManifestDecl {
        assets: opt_path("assets")?,
        server: opt_path("server")?,
        spa: object.get("spa").and_then(Value::as_bool).unwrap_or(false),
        bindings: object
            .get("bindings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        crons: object
            .get("crons")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

fn within(root: &str, path: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

fn resolve_entry(
    files: &BTreeMap<String, Vec<u8>>,
    requested: Option<&str>,
) -> Result<String, ArtifactError> {
    if let Some(requested) = requested {
        let clean = normalize_path(requested).map_err(|_| {
            ArtifactError::invalid(
                format!("Entry file not found in files: {requested}"),
                "entry",
            )
        })?;
        return if files.contains_key(&clean) {
            Ok(clean)
        } else {
            Err(ArtifactError::invalid(
                format!("Entry file not found in files: {clean}"),
                "entry",
            ))
        };
    }
    if files.contains_key("index.html") {
        return Ok("index.html".to_string());
    }
    if files.contains_key("index.md") {
        return Ok("index.md".to_string());
    }
    if files.len() == 1 {
        return Ok(files.keys().next().unwrap().clone());
    }
    Err(ArtifactError::invalid(
        "Include \"index.html\" or \"index.md\", or specify \"entry\" when publishing multiple files",
        "entry",
    ))
}

struct Bundle {
    entry: String,
    manifest: Value,
    needs: Vec<String>,
    published: BTreeMap<String, Vec<u8>>,
}

fn bundle_needs(
    assets: &BTreeMap<String, Vec<u8>>,
    manifest: &Value,
    declared: &ManifestDecl,
    server_files: &BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let _ = server_files;
    let mut needs: Vec<String> = Vec::new();
    let push = |needs: &mut Vec<String>, cap: &str| {
        if !needs.iter().any(|n| n == cap) {
            needs.push(cap.to_string());
        }
    };
    if !assets.is_empty() {
        push(&mut needs, "static");
    }
    if manifest.get("spa").and_then(Value::as_bool) == Some(true) {
        push(&mut needs, "spa");
    }
    if declared.server.is_some() {
        push(&mut needs, "server-code");
    }
    for binding in &declared.bindings {
        if let Some(kind) = binding.get("kind").and_then(Value::as_str) {
            push(&mut needs, kind);
        }
    }
    if !declared.crons.is_empty() {
        push(&mut needs, "cron");
    }
    needs
}

fn read_bundle(
    files: &BTreeMap<String, Vec<u8>>,
    requested: Option<&str>,
    previous: Option<&str>,
) -> Result<Bundle, ArtifactError> {
    let invalid = |reason: String| ArtifactError::invalid(reason, "files");
    let Some(raw_manifest) = files.get(MANIFEST_FILE) else {
        let entry = resolve_entry(
            files,
            requested.or_else(|| previous.filter(|prev| files.contains_key(*prev))),
        )?;
        let manifest = json!({"spa": false, "bindings": [], "crons": []});
        let needs = bundle_needs(
            files,
            &manifest,
            &ManifestDecl {
                assets: None,
                server: None,
                spa: false,
                bindings: Vec::new(),
                crons: Vec::new(),
            },
            &BTreeMap::new(),
        );
        return Ok(Bundle {
            entry,
            manifest,
            needs,
            published: files.clone(),
        });
    };
    let declared = read_manifest(raw_manifest)?;
    if declared.assets.is_none() && declared.server.is_none() {
        return Err(invalid(
            "artifact.json must name an assets folder, a server bundle, or both".to_string(),
        ));
    }
    if declared.server.is_none() && (!declared.bindings.is_empty() || !declared.crons.is_empty()) {
        return Err(invalid(
            "artifact.json's bindings and crons need a server bundle".to_string(),
        ));
    }
    let mut migrations: Vec<String> = Vec::new();
    for binding in &declared.bindings {
        for migration in binding
            .get("migrations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if let Some(text) = migration.as_str() {
                migrations.push(normalize_path(text)?);
            }
        }
    }
    let roots: Vec<String> = [declared.assets.clone(), declared.server.clone()]
        .into_iter()
        .flatten()
        .chain(migrations.iter().cloned())
        .chain([MANIFEST_FILE.to_string()])
        .collect();
    for (i, a) in roots.iter().enumerate() {
        for b in roots.iter().skip(i + 1) {
            if within(a, b) || within(b, a) {
                return Err(invalid(format!(
                    "artifact.json's {a} and {b} overlap; keep assets, server and migrations apart"
                )));
            }
        }
    }
    let mut asset_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if let Some(assets) = &declared.assets {
        for (path, bytes) in files {
            if let Some(rel) = path.strip_prefix(&format!("{assets}/")) {
                asset_files.insert(rel.to_string(), bytes.clone());
            }
        }
        if asset_files.is_empty() {
            return Err(invalid(format!(
                "artifact.json's assets folder {assets} has no files"
            )));
        }
    }
    if let Some(server) = &declared.server
        && !files.contains_key(server)
    {
        return Err(invalid(format!(
            "artifact.json's server bundle {server} is missing"
        )));
    }
    for root in &migrations {
        if !files
            .keys()
            .any(|path| path.starts_with(&format!("{root}/")))
        {
            return Err(invalid(format!(
                "artifact.json's migrations folder {root} has no files"
            )));
        }
    }
    let mut server_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in files {
        let in_private = declared
            .server
            .as_ref()
            .is_some_and(|root| within(root, path))
            || migrations.iter().any(|root| within(root, path));
        if in_private {
            server_files.insert(path.clone(), bytes.clone());
        }
    }
    if declared.spa && !asset_files.contains_key("index.html") {
        return Err(invalid(format!(
            "A single-page app needs {}/index.html",
            declared.assets.as_deref().unwrap_or("its assets folder")
        )));
    }
    let mut manifest =
        json!({"spa": declared.spa, "bindings": declared.bindings, "crons": declared.crons});
    if let Some(assets) = &declared.assets {
        manifest["assets"] = json!(assets);
    }
    if let Some(server) = &declared.server {
        manifest["server"] = json!(server);
    }
    let entry = if declared.spa {
        "index.html".to_string()
    } else if declared.assets.is_none() {
        declared
            .server
            .clone()
            .unwrap_or_else(|| MANIFEST_FILE.to_string())
    } else {
        resolve_entry(
            &asset_files,
            requested.or_else(|| previous.filter(|prev| asset_files.contains_key(*prev))),
        )?
    };
    let published: BTreeMap<String, Vec<u8>> = files
        .iter()
        .filter(|(path, _)| {
            *path == MANIFEST_FILE
                || server_files.contains_key(path.as_str())
                || declared
                    .assets
                    .as_ref()
                    .is_some_and(|assets| within(assets, path))
        })
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    let needs = bundle_needs(&asset_files, &manifest, &declared, &server_files);
    Ok(Bundle {
        entry,
        manifest,
        needs,
        published,
    })
}

/// Local-provider capability/audience gate (upstream `requireSupport`
/// with only the local provider active).
fn require_support(needs: &[String], visibility: &str) -> Result<(), ArtifactError> {
    let mut lacking: Vec<String> = Vec::new();
    for need in needs {
        if need != "static" {
            lacking.push(format!("{need} support"));
        }
    }
    if visibility != "local" {
        lacking.push(format!("{visibility} artifacts"));
    }
    if lacking.is_empty() {
        return Ok(());
    }
    Err(ArtifactError::invalid(
        format!(
            "Provider local can't publish this artifact: it doesn't support {}. No active provider can.",
            lacking.join(", ")
        ),
        "provider",
    ))
}

fn save_snapshot(
    harness_root: &Path,
    id: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), ArtifactError> {
    let base = item_dir(harness_root, id);
    let parent = base.parent().unwrap_or(harness_root);
    std::fs::create_dir_all(parent).map_err(|e| ArtifactError::Provider(e.to_string()))?;
    let nonce = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let staging = base.with_extension(format!("staging-{nonce}"));
    let backup = base.with_extension(format!("backup-{nonce}"));
    let write_all = |dir: &Path| -> Result<(), ArtifactError> {
        std::fs::create_dir_all(dir).map_err(|e| ArtifactError::Provider(e.to_string()))?;
        for (rel, bytes) in files {
            let dest = dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| ArtifactError::Provider(e.to_string()))?;
            }
            std::fs::write(&dest, bytes).map_err(|e| ArtifactError::Provider(e.to_string()))?;
        }
        Ok(())
    };
    if let Err(error) = write_all(&staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    let had_existing = base.exists();
    if had_existing {
        std::fs::rename(&base, &backup).map_err(|e| ArtifactError::Provider(e.to_string()))?;
    }
    if let Err(error) = std::fs::rename(&staging, &base) {
        if had_existing {
            let _ = std::fs::rename(&backup, &base);
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ArtifactError::Provider(error.to_string()));
    }
    if had_existing {
        let _ = std::fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn read_snapshot_dir(base: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = if prefix.is_empty() {
                entry.file_name().to_string_lossy().to_string()
            } else {
                format!("{prefix}/{}", entry.file_name().to_string_lossy())
            };
            if path.is_dir() {
                walk(&path, &rel, out);
            } else if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                out.insert(rel, bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(base, "", &mut out);
    out
}

fn snapshot_entry(record: &ArtifactRecord) -> String {
    let manifest: Value = serde_json::from_str(&record.manifest_json).unwrap_or(Value::Null);
    match manifest.get("assets").and_then(Value::as_str) {
        Some(assets) => format!("{assets}/{}", record.entry),
        None => record.entry.clone(),
    }
}

/// Inline UTF-8 files (entry first) up to per-file/total caps.
fn inline_files(
    files: &BTreeMap<String, Vec<u8>>,
    entry: &str,
) -> (BTreeMap<String, String>, BTreeMap<String, i64>) {
    let mut keys: Vec<&String> = files.keys().collect();
    keys.sort_by(|a, b| {
        let rank = |path: &&String| if path.as_str() == entry { 0 } else { 1 };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    let mut inlined: BTreeMap<String, String> = BTreeMap::new();
    let mut omitted: BTreeMap<String, i64> = BTreeMap::new();
    let mut total = 0usize;
    for key in keys {
        let bytes = &files[key];
        let valid_utf8 = std::str::from_utf8(bytes).is_ok();
        if bytes.len() > INLINE_FILE_LIMIT
            || total + bytes.len() > INLINE_TOTAL_LIMIT
            || !valid_utf8
        {
            omitted.insert(key.clone(), bytes.len() as i64);
            continue;
        }
        inlined.insert(key.clone(), String::from_utf8_lossy(bytes).to_string());
        total += bytes.len();
    }
    (inlined, omitted)
}

async fn require_record(store: &ChatStore, id: &str) -> Result<ArtifactRecord, ArtifactError> {
    store
        .artifact_get(id)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?
        .ok_or_else(|| ArtifactError::NotFound(id.to_string()))
}

pub struct CreateInput {
    pub title: String,
    pub files: BTreeMap<String, Vec<u8>>,
    pub entry: Option<String>,
    pub provider: Option<String>,
    pub visibility: Option<String>,
    pub session_id: Option<String>,
    pub directory: String,
}

pub async fn create_artifact(
    store: &ChatStore,
    harness_root: &Path,
    input: CreateInput,
) -> Result<Value, ArtifactError> {
    require_enabled()?;
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err(ArtifactError::invalid(
            "Artifact title must not be empty",
            "title",
        ));
    }
    let files = normalize_files(&input.files)?;
    let bundle = read_bundle(&files, input.entry.as_deref(), None)?;
    let provider_id = input
        .provider
        .as_deref()
        .unwrap_or(LOCAL_PROVIDER_ID)
        .to_string();
    if provider_id == CONSOLE_PROVIDER_ID {
        return console_create(
            store,
            &CreateInput {
                provider: Some(CONSOLE_PROVIDER_ID.to_string()),
                ..input
            },
        )
        .await;
    }
    if provider_id != LOCAL_PROVIDER_ID {
        return Err(ArtifactError::ProviderNotFound(provider_id));
    }
    let visibility = input
        .visibility
        .clone()
        .unwrap_or_else(|| "local".to_string());
    require_support(&bundle.needs, &visibility)?;
    let id = new_id();
    let now = now_ms();
    let record = ArtifactRecord {
        id: id.clone(),
        project_id: PROJECT_ID.to_string(),
        session_id: input.session_id.clone(),
        directory: input.directory.clone(),
        provider: LOCAL_PROVIDER_ID.to_string(),
        title,
        entry: bundle.entry.clone(),
        url: view_url(&id),
        visibility: Some(visibility),
        destination: "local".to_string(),
        manifest_json: bundle.manifest.to_string(),
        receipt: None,
        time_created: now,
        time_updated: now,
    };
    save_snapshot(harness_root, &id, &bundle.published)?;
    store
        .artifact_create(&record)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?;
    Ok(info_json(&record))
}

pub async fn get_artifact(
    store: &ChatStore,
    harness_root: &Path,
    id: &str,
) -> Result<Value, ArtifactError> {
    require_enabled()?;
    let record = require_record(store, id).await?;
    if record.provider == CONSOLE_PROVIDER_ID {
        let files = console_read(store, id).await?;
        let (inlined, omitted) = inline_files(&files, &snapshot_entry(&record));
        return Ok(json!({
            "info": info_json(&record),
            "files": inlined,
            "omitted": omitted,
            "source": "console",
        }));
    }
    if record.provider != LOCAL_PROVIDER_ID {
        return Err(ArtifactError::ProviderNotFound(record.provider.clone()));
    }
    let dir = item_dir(harness_root, id);
    if !dir.is_dir() {
        return Err(ArtifactError::ProviderNotFound(record.provider.clone()));
    }
    let files = read_snapshot_dir(&dir);
    let (inlined, omitted) = inline_files(&files, &snapshot_entry(&record));
    Ok(json!({
        "info": info_json(&record),
        "files": inlined,
        "omitted": omitted,
        "source": "snapshot",
    }))
}

pub async fn list_artifacts(
    store: &ChatStore,
    session_id: Option<&str>,
    provider: Option<&str>,
) -> Result<Vec<Value>, ArtifactError> {
    require_enabled()?;
    let records = store
        .artifact_list(PROJECT_ID, session_id, provider)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?;
    Ok(records.iter().map(info_json).collect())
}

pub struct UpdateInput {
    pub title: Option<String>,
    pub files: BTreeMap<String, Vec<u8>>,
    pub entry: Option<String>,
    pub session_id: Option<String>,
    pub complete: bool,
}

pub async fn update_artifact(
    store: &ChatStore,
    harness_root: &Path,
    id: &str,
    input: UpdateInput,
) -> Result<Value, ArtifactError> {
    require_enabled()?;
    let existing = require_record(store, id).await?;
    if existing.provider == CONSOLE_PROVIDER_ID {
        let title = input
            .title
            .clone()
            .unwrap_or_else(|| existing.title.clone());
        let files = normalize_files(&input.files)?;
        let bundle = read_bundle(&files, input.entry.as_deref(), Some(&existing.entry))?;
        if bundle.entry != "index.html" && bundle.entry != "index.md" {
            return Err(ArtifactError::Provider(format!(
                "OpenCode Console opens artifacts at index.html or index.md, not {}",
                bundle.entry
            )));
        }
        let updated = console_update(
            store,
            id,
            &title,
            &bundle.published,
            &bundle.entry,
            input
                .session_id
                .as_deref()
                .or(existing.session_id.as_deref()),
        )
        .await?;
        let mut record = existing.clone();
        record.title = title;
        record.entry = bundle.entry.clone();
        record.manifest_json = bundle.manifest.to_string();
        record.url = updated["url"].as_str().unwrap_or(&existing.url).to_string();
        record.time_updated = now_ms();
        store
            .artifact_update(&record)
            .await
            .map_err(|e| ArtifactError::Provider(e.to_string()))?;
        return Ok(info_json(&record));
    }
    let title = match &input.title {
        Some(title) => {
            let trimmed = title.trim().to_string();
            if trimmed.is_empty() {
                return Err(ArtifactError::invalid(
                    "Artifact title must not be empty",
                    "title",
                ));
            }
            trimmed
        }
        None => existing.title.clone(),
    };
    let supplied = normalize_files(&input.files)?;
    let previous = if input.complete {
        BTreeMap::new()
    } else {
        read_snapshot_dir(&item_dir(harness_root, id))
    };
    let (_, omitted) = inline_files(&previous, &snapshot_entry(&existing));
    let existing_manifest: Value =
        serde_json::from_str(&existing.manifest_json).unwrap_or(Value::Null);
    let existing_assets = existing_manifest
        .get("assets")
        .and_then(Value::as_str)
        .map(str::to_string);
    let manifest_supplied = supplied.get(MANIFEST_FILE);
    let same_layout = match manifest_supplied {
        None => !previous.contains_key(MANIFEST_FILE),
        Some(raw) => {
            previous.contains_key(MANIFEST_FILE)
                && existing_assets.is_some()
                && read_manifest(raw).ok().and_then(|m| m.assets) == existing_assets
        }
    };
    let mut merged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if same_layout {
        for (path, bytes) in &previous {
            let in_omitted = omitted.contains_key(path);
            let in_assets = existing_assets
                .as_ref()
                .is_none_or(|assets| path.starts_with(&format!("{assets}/")));
            if in_omitted && in_assets {
                merged.insert(path.clone(), bytes.clone());
            }
        }
    }
    merged.extend(supplied);
    let bundle = read_bundle(&merged, input.entry.as_deref(), Some(&existing.entry))?;
    let visibility = existing
        .visibility
        .clone()
        .unwrap_or_else(|| "local".to_string());
    require_support(&bundle.needs, &visibility)?;
    let now = now_ms();
    let record = ArtifactRecord {
        title,
        entry: bundle.entry.clone(),
        manifest_json: bundle.manifest.to_string(),
        session_id: input.session_id.clone().or(existing.session_id.clone()),
        time_updated: now,
        url: existing.url.clone(),
        ..existing.clone()
    };
    save_snapshot(harness_root, id, &bundle.published)?;
    store
        .artifact_update(&record)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?;
    Ok(info_json(&record))
}

pub async fn remove_artifact(
    store: &ChatStore,
    harness_root: &Path,
    id: &str,
) -> Result<(), ArtifactError> {
    require_enabled()?;
    let existing = require_record(store, id).await?;
    if existing.provider == CONSOLE_PROVIDER_ID {
        console_delete(store, id).await?;
        store
            .artifact_delete(id)
            .await
            .map_err(|e| ArtifactError::Provider(e.to_string()))?;
        return Ok(());
    }
    let dir = item_dir(harness_root, id);
    let _ = std::fs::remove_dir_all(&dir);
    store
        .artifact_delete(id)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?;
    Ok(())
}

fn mime_for_path(path: &str, bytes: &[u8]) -> String {
    let by_ext = match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => Some("text/html"),
        "css" => Some("text/css"),
        "js" | "mjs" => Some("application/javascript"),
        "ts" => Some("video/mp2t"),
        "json" => Some("application/json"),
        "md" => Some("text/markdown"),
        "txt" => Some("text/plain"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "pdf" => Some("application/pdf"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    };
    if let Some(mime) = by_ext {
        return if mime.starts_with("text/")
            || mime == "application/javascript"
            || mime == "application/json"
        {
            format!("{mime}; charset=utf-8")
        } else {
            mime.to_string()
        };
    }
    // Magic sniffing (upstream Mime.detect essentials).
    let sniffed = if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else if bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    };
    match sniffed {
        Some(mime) => mime.to_string(),
        None => {
            if std::str::from_utf8(bytes).is_ok() {
                "text/plain; charset=utf-8".to_string()
            } else {
                "application/octet-stream".to_string()
            }
        }
    }
}

pub async fn read_local_file(
    store: &ChatStore,
    harness_root: &Path,
    id: &str,
    subpath: Option<&str>,
) -> Result<(Vec<u8>, String), ArtifactError> {
    require_enabled()?;
    let record = require_record(store, id).await?;
    if record.provider != LOCAL_PROVIDER_ID {
        return Err(ArtifactError::invalid(
            format!(
                "Artifact {id} is hosted by provider \"{}\", not the local server",
                record.provider
            ),
            "artifactID",
        ));
    }
    let requested = match subpath {
        Some(raw) if !raw.trim().is_empty() => normalize_path(raw)?,
        _ => record.entry.clone(),
    };
    let manifest: Value = serde_json::from_str(&record.manifest_json).unwrap_or(Value::Null);
    let mut target = item_dir(harness_root, id);
    if let Some(assets) = manifest.get("assets").and_then(Value::as_str) {
        target = target.join(assets.replace('/', std::path::MAIN_SEPARATOR_STR));
    }
    target = target.join(requested.replace('/', std::path::MAIN_SEPARATOR_STR));
    let is_file = std::fs::metadata(&target).is_ok_and(|meta| meta.is_file());
    if !is_file {
        return Err(ArtifactError::invalid(
            format!("file not found: {requested}"),
            "path",
        ));
    }
    let bytes = std::fs::read(&target).map_err(|e| ArtifactError::Provider(e.to_string()))?;
    let mime = mime_for_path(&requested, &bytes);
    Ok((bytes, mime))
}

// ---------------------------------------------------------------------------
// Tools (dispatch entry points)

fn files_from_json(value: &Value) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let Some(object) = value.as_object() else {
        return Err("files must be an object of path → text content".to_string());
    };
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, content) in object {
        let Some(text) = content.as_str() else {
            return Err(format!("file '{path}' content must be a string"));
        };
        out.insert(path.clone(), text.as_bytes().to_vec());
    }
    Ok(out)
}

/// Reads a source folder for artifact_create/update (upstream
/// `readFolder`, confined per the module divergence note).
async fn read_folder(
    ctx: &ToolContext,
    directory: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let base = if Path::new(directory).is_absolute() {
        PathBuf::from(directory)
    } else {
        ctx.workspace.join(directory)
    };
    let refuse = |message: String| ToolOutcome::err(format!("Error: {message}"));
    let _ = &refuse;
    let canonical = tokio::fs::canonicalize(&base)
        .await
        .map_err(|_| format!("Error: Unable to read {directory}"))?;
    if !canonical.is_dir() {
        return Err(format!("Error: {directory} is not a folder"));
    }
    // Outside-workspace reads need broker approval.
    let workspace_canonical = tokio::fs::canonicalize(&ctx.workspace)
        .await
        .unwrap_or_else(|_| ctx.workspace.clone());
    if !canonical.starts_with(&workspace_canonical) {
        if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
            == stark_sandbox::ApprovalPolicy::Never
        {
            return Err(format!(
                "Error: reading '{directory}' outside the workspace requires approval, but approval policy is 'never'"
            ));
        }
        if ctx.depth > 0 {
            return Err(format!(
                "Error: reading '{directory}' outside the workspace requires approval; subagents run non-interactively"
            ));
        }
        let question = json!({
            "id": "artifact-read-folder",
            "question": format!("Publish files from '{}' outside the workspace?", canonical.display()),
            "options": ["Approve", "Deny"],
        });
        let answers = ctx
            .questions
            .ask(&ctx.chat_id, vec![question], 180)
            .await
            .map_err(|e| e.to_string())?;
        let approved = answers.iter().any(|answer| {
            answer
                .get("selected")
                .and_then(Value::as_array)
                .is_some_and(|selected| {
                    selected.iter().any(|item| {
                        item.as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case("approve"))
                    })
                })
        });
        if !approved {
            return Err(format!(
                "Error: reading '{directory}' outside the workspace was not approved"
            ));
        }
    }
    // Optional manifest restricts what gets published.
    let manifest_path = canonical.join(MANIFEST_FILE);
    let declared = match tokio::fs::symlink_metadata(&manifest_path).await {
        Ok(meta) if meta.file_type().is_file() && !meta.file_type().is_symlink() => {
            let raw = tokio::fs::read(&manifest_path)
                .await
                .map_err(|e| format!("Error: {e}"))?;
            Some(read_manifest(&raw).map_err(|e| format!("Error: {}", e.message()))?)
        }
        Ok(_) => {
            return Err(format!(
                "Error: Can't publish {MANIFEST_FILE}: symlinks and special files aren't published"
            ));
        }
        Err(_) => None,
    };
    let mut roots: Vec<String> = Vec::new();
    match &declared {
        Some(decl) => {
            if let Some(assets) = &decl.assets {
                roots.push(assets.clone());
            }
            if let Some(server) = &decl.server {
                roots.push(server.clone());
            }
            for binding in &decl.bindings {
                for migration in binding
                    .get("migrations")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    if let Some(text) = migration.as_str()
                        && let Ok(clean) = normalize_path(text)
                    {
                        roots.push(clean);
                    }
                }
            }
        }
        None => roots.push(String::new()),
    }
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if declared.is_some() {
        let raw = tokio::fs::read(&manifest_path)
            .await
            .map_err(|e| format!("Error: {e}"))?;
        out.insert(MANIFEST_FILE.to_string(), raw);
    }
    let mut pending: Vec<String> = roots;
    let mut total: u64 = 0;
    while let Some(relative) = pending.pop() {
        let absolute = if relative.is_empty() {
            canonical.clone()
        } else {
            canonical.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
        };
        let metadata = match tokio::fs::symlink_metadata(&absolute).await {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "Error: Can't publish {relative}: symlinks and special files aren't published"
            ));
        }
        if file_type.is_dir() {
            let mut entries = tokio::fs::read_dir(&absolute)
                .await
                .map_err(|e| format!("Error: {e}"))?;
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name == "node_modules" {
                    continue;
                }
                pending.push(if relative.is_empty() {
                    name
                } else {
                    format!("{relative}/{name}")
                });
            }
            continue;
        }
        if !file_type.is_file() {
            return Err(format!(
                "Error: Can't publish {relative}: symlinks and special files aren't published"
            ));
        }
        let size = metadata.len();
        if size > MAX_FILE_BYTES {
            return Err(format!(
                "Error: {relative} is over the 25 MiB limit for one file"
            ));
        }
        total += size;
        if total > MAX_TOTAL_BYTES {
            return Err("Error: The folder is over the 100 MiB limit".to_string());
        }
        let bytes = tokio::fs::read(&absolute)
            .await
            .map_err(|e| format!("Error: {e}"))?;
        out.insert(relative, bytes);
    }
    Ok(out)
}

#[allow(clippy::result_large_err)]
async fn source_files(
    ctx: &ToolContext,
    args: &Value,
) -> Result<(BTreeMap<String, Vec<u8>>, bool), ToolOutcome> {
    let files = args.get("files");
    let directory = args.get("directory").and_then(Value::as_str);
    match (files, directory) {
        (Some(value), None) => match files_from_json(value) {
            Ok(files) => Ok((files, false)),
            Err(error) => Err(ToolOutcome::err(format!("Error: {error}"))),
        },
        (None, Some(directory)) => match read_folder(ctx, directory).await {
            Ok(files) => Ok((files, true)),
            Err(error) => Err(ToolOutcome::err(error)),
        },
        _ => Err(ToolOutcome::err("Error: Pass either files or directory")),
    }
}

#[allow(clippy::result_large_err)]
async fn open_store(ctx: &ToolContext) -> Result<ChatStore, ToolOutcome> {
    ChatStore::open(ctx.harness_root.as_path())
        .await
        .map_err(|error| ToolOutcome::err(format!("Error: {error}")))
}

fn artifact_failure(error: &ArtifactError) -> ToolOutcome {
    ToolOutcome::err(format!("Error: {}", error.message()))
}

pub async fn artifact_create(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    if !enabled() {
        return ToolOutcome::err("Error: artifacts are disabled");
    }
    let (files, _complete) = match source_files(ctx, args).await {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };
    let store = match open_store(ctx).await {
        Ok(store) => store,
        Err(outcome) => return outcome,
    };
    let input = CreateInput {
        title: args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        files,
        entry: args
            .get("entry")
            .and_then(Value::as_str)
            .map(str::to_string),
        provider: args
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
        visibility: args
            .get("visibility")
            .and_then(Value::as_str)
            .map(str::to_string),
        session_id: Some(ctx.chat_id.clone()),
        directory: ctx.workspace.to_string_lossy().to_string(),
    };
    match create_artifact(&store, ctx.harness_root.as_path(), input).await {
        Ok(info) => ToolOutcome::ok(format!(
            "Published {} ({} via {}): {}",
            info["title"].as_str().unwrap_or(""),
            info["id"].as_str().unwrap_or(""),
            info["provider"].as_str().unwrap_or(""),
            info["url"].as_str().unwrap_or("")
        ))
        .with_metadata(info),
        Err(error) => artifact_failure(&error),
    }
}

pub async fn artifact_read(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(id) = args.get("id").and_then(Value::as_str) else {
        return ToolOutcome::err("Error: id is required");
    };
    let store = match open_store(ctx).await {
        Ok(store) => store,
        Err(outcome) => return outcome,
    };
    match get_artifact(&store, ctx.harness_root.as_path(), id).await {
        Ok(content) => {
            let omitted = content
                .get("omitted")
                .and_then(Value::as_object)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|(path, bytes)| format!("{path} ({bytes} bytes)"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let files_count = content
                .get("files")
                .and_then(Value::as_object)
                .map(|f| f.len())
                .unwrap_or(0);
            let title = content["info"]["title"].as_str().unwrap_or("");
            ToolOutcome::ok(format!(
                "{title} ({id} · {files_count} files){}",
                if omitted.is_empty() {
                    String::new()
                } else {
                    format!("; omitted: {omitted}")
                }
            ))
            .with_metadata(content)
        }
        Err(error) => artifact_failure(&error),
    }
}

pub async fn artifact_update(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(id) = args.get("id").and_then(Value::as_str) else {
        return ToolOutcome::err("Error: id is required");
    };
    let (files, complete) = match source_files(ctx, args).await {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };
    let store = match open_store(ctx).await {
        Ok(store) => store,
        Err(outcome) => return outcome,
    };
    let input = UpdateInput {
        title: args
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string),
        files,
        entry: args
            .get("entry")
            .and_then(Value::as_str)
            .map(str::to_string),
        session_id: Some(ctx.chat_id.clone()),
        complete,
    };
    match update_artifact(&store, ctx.harness_root.as_path(), id, input).await {
        Ok(info) => ToolOutcome::ok(format!(
            "Updated {} ({}): {}",
            info["title"].as_str().unwrap_or(""),
            info["id"].as_str().unwrap_or(""),
            info["url"].as_str().unwrap_or("")
        ))
        .with_metadata(info),
        Err(error) => artifact_failure(&error),
    }
}

pub async fn artifact_delete(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(id) = args.get("id").and_then(Value::as_str) else {
        return ToolOutcome::err("Error: id is required");
    };
    let store = match open_store(ctx).await {
        Ok(store) => store,
        Err(outcome) => return outcome,
    };
    match remove_artifact(&store, ctx.harness_root.as_path(), id).await {
        Ok(()) => ToolOutcome::ok(format!("Deleted {id}"))
            .with_metadata(json!({"id": id, "deleted": true})),
        Err(error) => artifact_failure(&error),
    }
}

// ---------------------------------------------------------------------------
// Console provider (transport in stark-core::console_artifacts;
// bundle/entry policy stays here with the local provider)

/// Creates a Console artifact (upstream provider create): entry
/// must be index.html/index.md, slug from title + id suffix.
pub async fn console_create(
    store: &ChatStore,
    input: &CreateInput,
) -> Result<Value, ArtifactError> {
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err(ArtifactError::invalid(
            "Artifact title must not be empty",
            "title",
        ));
    }
    let files = normalize_files(&input.files)?;
    let bundle = read_bundle(&files, input.entry.as_deref(), None)?;
    if bundle.entry != "index.html" && bundle.entry != "index.md" {
        return Err(ArtifactError::Provider(format!(
            "OpenCode Console opens artifacts at index.html or index.md, not {}",
            bundle.entry
        )));
    }
    require_support(&bundle.needs, "private")?;
    let destination = stark_store::console_artifacts::destination_workspace(store)
        .await
        .map_err(ArtifactError::Provider)?;
    let id = new_id();
    let slug = stark_store::console_artifacts::create_slug(&title, &id);
    let url = stark_store::console_artifacts::publish(
        store,
        &slug,
        &title,
        &bundle.published,
        false,
        input.session_id.as_deref(),
    )
    .await
    .map_err(ArtifactError::Provider)?;
    stark_store::console_artifacts::slug_set(store, &id, &slug).await;
    let now = now_ms();
    let record = ArtifactRecord {
        id: id.clone(),
        project_id: PROJECT_ID.to_string(),
        session_id: input.session_id.clone(),
        directory: input.directory.clone(),
        provider: CONSOLE_PROVIDER_ID.to_string(),
        title,
        entry: bundle.entry.clone(),
        url,
        visibility: Some("private".to_string()),
        destination,
        manifest_json: bundle.manifest.to_string(),
        receipt: Some(slug),
        time_created: now,
        time_updated: now,
    };
    store
        .artifact_create(&record)
        .await
        .map_err(|e| ArtifactError::Provider(e.to_string()))?;
    Ok(info_json(&record))
}

pub async fn console_read(
    store: &ChatStore,
    id: &str,
) -> Result<BTreeMap<String, Vec<u8>>, ArtifactError> {
    let slug = stark_store::console_artifacts::slug_get(store, id)
        .await
        .ok_or_else(|| ArtifactError::Provider(format!("No OpenCode Console artifact for {id}")))?;
    stark_store::console_artifacts::read_files(store, &slug)
        .await
        .map_err(ArtifactError::Provider)
}

pub async fn console_update(
    store: &ChatStore,
    id: &str,
    title: &str,
    files: &BTreeMap<String, Vec<u8>>,
    entry: &str,
    session_id: Option<&str>,
) -> Result<Value, ArtifactError> {
    let slug = stark_store::console_artifacts::slug_get(store, id)
        .await
        .ok_or_else(|| ArtifactError::Provider(format!("No OpenCode Console artifact for {id}")))?;
    if entry != "index.html" && entry != "index.md" {
        return Err(ArtifactError::Provider(format!(
            "OpenCode Console opens artifacts at index.html or index.md, not {entry}"
        )));
    }
    let url = stark_store::console_artifacts::publish(store, &slug, title, files, true, session_id)
        .await
        .map_err(ArtifactError::Provider)?;
    Ok(json!({"url": url}))
}

pub async fn console_delete(store: &ChatStore, id: &str) -> Result<(), ArtifactError> {
    let slug = stark_store::console_artifacts::slug_get(store, id)
        .await
        .ok_or_else(|| ArtifactError::Provider(format!("No OpenCode Console artifact for {id}")))?;
    stark_store::console_artifacts::delete_artifact(store, &slug)
        .await
        .map_err(ArtifactError::Provider)?;
    stark_store::console_artifacts::slug_remove(store, id).await;
    Ok(())
}

pub fn slugify(title: &str) -> Option<String> {
    stark_store::console_artifacts::slugify(title)
}

pub fn console_workspace_of(value: &Value) -> Result<String, String> {
    stark_store::console_artifacts::workspace_of(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QuestionBroker;
    use std::sync::Arc;

    fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        pairs
            .iter()
            .map(|(path, content)| (path.to_string(), content.as_bytes().to_vec()))
            .collect()
    }

    #[tokio::test]
    async fn service_create_get_update_view_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let info = create_artifact(
            &store,
            dir.path(),
            CreateInput {
                title: "Page".to_string(),
                files: files(&[("index.html", "<h1>hi</h1>"), ("app.js", "console.log(1)")]),
                entry: None,
                provider: None,
                visibility: None,
                session_id: None,
                directory: dir.path().to_string_lossy().to_string(),
            },
        )
        .await
        .unwrap();
        assert_eq!(info["entry"], "index.html");
        assert_eq!(info["provider"], "local");
        let id = info["id"].as_str().unwrap().to_string();

        let content = get_artifact(&store, dir.path(), &id).await.unwrap();
        assert_eq!(content["source"], "snapshot");
        assert_eq!(content["files"]["index.html"], "<h1>hi</h1>");

        // View serves entry by default and subpaths by name.
        let (bytes, mime) = read_local_file(&store, dir.path(), &id, None)
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), "<h1>hi</h1>");
        assert!(mime.starts_with("text/html"), "{mime}");
        let (bytes, mime) = read_local_file(&store, dir.path(), &id, Some("app.js"))
            .await
            .unwrap();
        assert!(mime.starts_with("application/javascript"), "{mime}");
        assert_eq!(String::from_utf8_lossy(&bytes), "console.log(1)");
        assert!(
            read_local_file(&store, dir.path(), &id, Some("../escape"))
                .await
                .is_err()
        );

        // spa needs capability the local provider lacks.
        let spa = create_artifact(
            &store,
            dir.path(),
            CreateInput {
                title: "SPA".to_string(),
                files: files(&[
                    ("artifact.json", "{\"assets\":\"dist\",\"spa\":true}"),
                    ("dist/index.html", "<h1>x</h1>"),
                ]),
                entry: None,
                provider: None,
                visibility: None,
                session_id: None,
                directory: String::new(),
            },
        )
        .await;
        assert!(spa.is_err(), "spa refused locally: {spa:?}");

        // assets manifest publishes only the assets folder publicly,
        // snapshot keeps manifest + assets.
        let bundled = create_artifact(
            &store,
            dir.path(),
            CreateInput {
                title: "Bundled".to_string(),
                files: files(&[
                    ("artifact.json", "{\"assets\":\"dist\"}"),
                    ("dist/index.html", "<h1>bundle</h1>"),
                    ("secret.txt", "not published"),
                ]),
                entry: None,
                provider: None,
                visibility: None,
                session_id: None,
                directory: String::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(bundled["entry"], "index.html");
        let bundled_id = bundled["id"].as_str().unwrap().to_string();
        let content = get_artifact(&store, dir.path(), &bundled_id).await.unwrap();
        assert!(
            content["files"].get("dist/index.html").is_some(),
            "{content}"
        );
        assert!(content["files"].get("secret.txt").is_none(), "{content}");

        // Update replaces text files; omitted binary stays.
        let updated = update_artifact(
            &store,
            dir.path(),
            &id,
            UpdateInput {
                title: None,
                files: files(&[("index.html", "<h1>bye</h1>")]),
                entry: None,
                session_id: None,
                complete: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(updated["title"], "Page");
        let content = get_artifact(&store, dir.path(), &id).await.unwrap();
        assert_eq!(content["files"]["index.html"], "<h1>bye</h1>");
        assert!(content["files"].get("app.js").is_none(), "{content}");

        remove_artifact(&store, dir.path(), &id).await.unwrap();
        assert!(get_artifact(&store, dir.path(), &id).await.is_err());
    }

    #[tokio::test]
    async fn tools_create_read_and_directory_publish() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir_all(site.join("sub")).unwrap();
        std::fs::write(site.join("index.html"), "<p>dir</p>").unwrap();
        std::fs::write(site.join("sub/page.txt"), "page").unwrap();
        std::fs::write(site.join(".hidden"), "skip").unwrap();
        let ctx = ToolContext::new(dir.path(), "art-test", Arc::new(QuestionBroker::new()))
            .with_scope("developer");

        let created = crate::dispatch(
            "artifact_create",
            &json!({"title": "FromDir", "directory": "site"}),
            &ctx,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        let info = created.metadata.clone().expect("info metadata");
        let id = info["id"].as_str().unwrap().to_string();
        let read = crate::dispatch("artifact_read", &json!({"id": id}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
        let content = read.metadata.expect("content metadata");
        assert_eq!(content["files"]["index.html"], "<p>dir</p>");
        assert_eq!(content["files"]["sub/page.txt"], "page");
        assert!(content["files"].get(".hidden").is_none(), "{content}");
    }
}
