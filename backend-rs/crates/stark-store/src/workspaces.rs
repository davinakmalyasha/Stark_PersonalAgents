use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Token stored in `workspaces.json` instead of a machine-specific absolute
/// prefix. The active value comes from `STARK_PROJECTS_ROOT` (or the platform
/// default), so the same registry resolves on a laptop and on a VPS with a
/// completely different folder layout.
pub const PROJECTS_ROOT_TOKEN: &str = "%PROJECTS_ROOT%";

/// Canonical project for everything that is not a folder project: the
/// harness root itself (Main). Registered like any other workspace so chats,
/// memory, sessions, and cloud handoffs all point at a real record.
pub const HARNESS_WORKSPACE_ID: &str = "ws-harness";
pub const HARNESS_WORKSPACE_NAME: &str = "Main";

/// Canonical project for the DFD client folder that lives under the harness
/// root. It is a real folder project bound to the `dfd` agent.
pub const DFD_WORKSPACE_ID: &str = "ws-dfd";
pub const DFD_WORKSPACE_NAME: &str = "DFD";
/// Physical folder under the harness root backing [`DFD_WORKSPACE_ID`].
pub const DFD_FOLDER: &str = "_dfd";

/// Maps a legacy virtual workspace id onto its canonical project id.
/// `_general`/`_personal`/`_house` were the harness-root rooms;
/// `_dfd` was the folder under the harness root. Unknown ids (including
/// real `ws-…` ids) pass through unchanged; empty means the harness.
pub fn canonical_workspace_id(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "_general" | "_personal" | "_house" | "" => HARNESS_WORKSPACE_ID.to_string(),
        "_dfd" => DFD_WORKSPACE_ID.to_string(),
        _ => id.trim().to_string(),
    }
}

/// True for the pre-canonical virtual workspace ids.
pub fn is_legacy_virtual_workspace_id(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "_general" | "_personal" | "_house" | "_dfd"
    )
}

/// Scratch folders back sessions without a project but are hidden from
/// project lists and updates (upstream `visibleProject`).
pub fn is_scratch_workspace_id(id: &str) -> bool {
    id.starts_with("scratch-")
}

/// Rejects repository URLs that can be interpreted as command-line options or
/// Git remote helpers. `git clone` runs on the host, so `ext::`/`--upload-pack`
/// inputs must never reach it.
pub fn validate_repo_url(repo: &str) -> Result<(), String> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err("repository URL is empty".to_string());
    }
    if repo.starts_with('-') {
        return Err(format!("repository URL cannot start with '-': {repo}"));
    }
    if let Some((helper, _)) = repo.split_once("::")
        && !helper.contains("://")
        && !helper.contains('@')
        && helper.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
    {
        return Err("Git remote helpers (scheme::address) are not allowed".to_string());
    }
    if repo
        .chars()
        .any(|character| character.is_control() || character == '\0')
    {
        return Err("repository URL contains control characters".to_string());
    }
    Ok(())
}

/// Git branch name check for values that reach `git clone --branch` or
/// `git branch`.
pub fn validate_branch_name(branch: &str) -> Result<(), String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("branch name is empty".to_string());
    }
    if branch.starts_with('-') {
        return Err(format!("branch name cannot start with '-': {branch}"));
    }
    if branch.chars().any(|character| {
        character.is_control()
            || character.is_whitespace()
            || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) || branch.contains("..")
        || branch.ends_with('/')
        || branch.starts_with('/')
    {
        return Err(format!("invalid branch name: {branch}"));
    }
    Ok(())
}

/// Workspace ids become registry keys and can be used in on-disk paths by
/// callers; keep them a single safe component.
pub fn validate_workspace_id(id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("workspace id is required".to_string());
    }
    if id == "." || id == ".." || id.contains("..") {
        return Err(format!("invalid workspace id: {id}"));
    }
    if id
        .chars()
        .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':'))
    {
        return Err(format!("invalid workspace id: {id}"));
    }
    Ok(())
}

/// Converts a package/manifest relative path into a path that cannot escape
/// the projects root. Returns `None` for absolute paths, drive letters, `.`,
/// `..`, empty components, or control characters.
pub fn safe_relative_path(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty()
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.contains(':')
        || value.chars().any(char::is_control)
    {
        return None;
    }
    let mut path = PathBuf::new();
    for part in value.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

/// Root that project folders live under on this machine.
///
/// `STARK_PROJECTS_ROOT` wins. Platform defaults keep the old Windows layout
/// and give Linux/macOS a sane, writable location instead of a literal
/// `D:\MyProject` directory name.
pub fn projects_root() -> PathBuf {
    if let Ok(raw) = std::env::var("STARK_PROJECTS_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"D:\MyProject")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/srv/stark-projects")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    /// Absolute path on the machine that wrote the record. Always present so
    /// older readers keep working; recomputed from `root`/`rel` on read.
    #[serde(default)]
    pub path: String,
    /// Portable prefix: currently only `PROJECTS_ROOT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Path relative to `root`, using `/` separators for portability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel: Option<String>,
    /// Optional source repository. When present, a missing folder can be
    /// re-cloned on any machine instead of staying "missing" forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Agent a run in this workspace routes to when the chat does not name
    /// one (workspace binding). Only canonical records set this today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_key: Option<String>,
    #[serde(rename = "addedAt", default)]
    pub added_at: String,
    /// Upstream project icon override/color (canonical project API).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_color: Option<String>,
    /// Upstream project `commands.start` setup script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands_start: Option<String>,
    /// Archive stamp (upstream `time.archived`); archival itself is
    /// sweep-driven upstream and not yet automatic in Stark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    workspaces: Vec<WorkspaceRecord>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceRegistry {
    harness_root: PathBuf,
}

impl WorkspaceRegistry {
    pub fn new(harness_root: impl Into<PathBuf>) -> Self {
        Self {
            harness_root: harness_root.into(),
        }
    }

    fn registry_path(&self) -> PathBuf {
        self.harness_root
            .join(".deep_agents")
            .join("workspaces.json")
    }

    fn load(&self) -> RegistryFile {
        let path = self.registry_path();
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, registry: &RegistryFile) -> Result<(), String> {
        let path = self.registry_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create registry directory: {error}"))?;
        }
        let text = serde_json::to_string_pretty(registry)
            .map_err(|error| format!("failed to serialize workspace registry: {error}"))?;
        // Atomic: temp + rename with a .bak of the previous registry.
        if path.is_file() {
            let _ = std::fs::copy(&path, path.with_extension("json.bak"));
        }
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, text)
            .map_err(|error| format!("failed to write workspace registry: {error}"))?;
        std::fs::rename(&temp, &path)
            .map_err(|error| format!("failed to write workspace registry: {error}"))
    }

    /// Records with `path` resolved for this machine.
    pub fn list(&self) -> Vec<WorkspaceRecord> {
        let root = projects_root();
        self.load()
            .workspaces
            .into_iter()
            .map(|record| resolve_record(record, &root))
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<WorkspaceRecord> {
        self.list().into_iter().find(|workspace| workspace.id == id)
    }

    /// Resolves a directory directly under `<harness_root>/scratch/<uuid>`
    /// to its `scratch-<uuid>` project id (upstream `Project.resolve`).
    fn scratch_resolution(&self, directory: &str) -> Option<(String, PathBuf)> {
        let raw = directory.trim();
        if raw.is_empty() {
            return None;
        }
        let absolute = std::path::absolute(Path::new(raw)).ok()?;
        let canonical = std::fs::canonicalize(&absolute).unwrap_or_else(|_| absolute.clone());
        let root = std::path::absolute(&self.harness_root).ok()?;
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        if canonical.parent()? != root.join("scratch").as_path() {
            return None;
        }
        let name = canonical.file_name()?.to_str()?;
        let parsed = Uuid::parse_str(name).ok()?;
        if parsed.get_version_num() != 4 {
            return None;
        }
        Some((format!("scratch-{name}"), absolute))
    }

    pub fn scratch_project_id(&self, directory: &str) -> Option<String> {
        self.scratch_resolution(directory).map(|(id, _)| id)
    }

    /// Persists (when the folder exists) and returns the hidden scratch
    /// project row. An existing row is kept unchanged, matching upstream
    /// `upsertProject`'s conflict behavior.
    pub fn ensure_scratch_project(
        &self,
        directory: &str,
    ) -> Result<Option<WorkspaceRecord>, String> {
        let Some((id, absolute)) = self.scratch_resolution(directory) else {
            return Ok(None);
        };
        if let Some(existing) = self.get(&id) {
            return Ok(Some(existing));
        }
        if !absolute.is_dir() {
            return Ok(None);
        }
        let record = WorkspaceRecord {
            id,
            name: String::new(),
            path: absolute.to_string_lossy().to_string(),
            root: None,
            rel: None,
            repo: None,
            branch: None,
            agent_key: None,
            added_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        };
        let mut registry = self.load();
        if !registry
            .workspaces
            .iter()
            .any(|workspace| workspace.id == record.id)
        {
            registry.workspaces.push(record.clone());
            self.save(&registry)?;
        }
        Ok(Some(resolve_record(record, &projects_root())))
    }

    /// Applies upstream `project.update` field semantics and returns
    /// the updated record (resolved). `name`/`icon_*`/`commands_start`
    /// use Option<Option<T>>: outer None = untouched, inner None =
    /// cleared (upstream empty-string clears name/icon, empty start
    /// clears commands).
    #[allow(clippy::too_many_arguments)]
    pub fn update_project(
        &self,
        id: &str,
        canonical: Option<&str>,
        name: Option<Option<&str>>,
        icon_override: Option<Option<&str>>,
        icon_color: Option<Option<&str>>,
        commands_start: Option<Option<&str>>,
    ) -> Result<Option<WorkspaceRecord>, String> {
        let mut registry = self.load();
        let Some(stored) = registry.workspaces.iter_mut().find(|w| w.id == id) else {
            return Ok(None);
        };
        if let Some(canonical) = canonical {
            let absolute = std::path::absolute(Path::new(canonical))
                .unwrap_or_else(|_| PathBuf::from(canonical));
            let (root, rel) = portable_parts(&absolute);
            stored.path = absolute.to_string_lossy().to_string();
            stored.root = root;
            stored.rel = rel;
        }
        // Upstream update: `value || null` — empty string clears,
        // anything else (including whitespace) is stored verbatim.
        if let Some(name) = name {
            stored.name = name.unwrap_or("").to_string();
        }
        if let Some(override_) = icon_override {
            stored.icon_url_override = override_.map(str::to_string).filter(|v| !v.is_empty());
        }
        if let Some(color) = icon_color {
            stored.icon_color = color.map(str::to_string).filter(|v| !v.is_empty());
        }
        if let Some(start) = commands_start {
            stored.commands_start = start.map(str::to_string).filter(|v| !v.is_empty());
        }
        stored.updated_at =
            Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        let updated = resolve_record(stored.clone(), &projects_root());
        self.save(&registry)?;
        Ok(Some(updated))
    }

    pub fn find_by_path(&self, path: &str) -> Option<WorkspaceRecord> {
        let key = normalize_path(path);
        self.list()
            .into_iter()
            .find(|workspace| normalize_path(&workspace.path) == key)
    }

    /// Adds a folder. When it lives under the projects root, the record is
    /// stored portably (`%PROJECTS_ROOT%` + relative path) so importing the
    /// registry on another machine resolves to that machine's root.
    pub fn add(&self, folder_path: &str, name: &str) -> Result<WorkspaceRecord, String> {
        let folder = folder_path.trim();
        if folder.is_empty() {
            return Err("path is required".to_string());
        }
        let absolute = std::path::absolute(Path::new(folder))
            .map_err(|error| format!("invalid path: {error}"))?;
        if !absolute.is_dir() {
            return Err(format!("folder not found: {}", absolute.display()));
        }
        let path = absolute.to_string_lossy().to_string();
        let key = normalize_path(&path);

        let mut registry = self.load();
        if let Some(existing) = registry
            .workspaces
            .iter()
            .find(|workspace| normalize_path(&workspace.path) == key)
        {
            return Ok(resolve_record(existing.clone(), &projects_root()));
        }

        let name = if name.trim().is_empty() {
            absolute
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| "Workspace".to_string())
        } else {
            name.trim().to_string()
        };
        let (root, rel) = portable_parts(&absolute);
        let record = WorkspaceRecord {
            id: format!("ws-{}", &Uuid::new_v4().simple().to_string()[..8]),
            name,
            path,
            root,
            rel,
            repo: None,
            branch: None,
            agent_key: None,
            added_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        };
        registry.workspaces.push(record.clone());
        self.save(&registry)?;
        Ok(resolve_record(record, &projects_root()))
    }

    /// Adds a folder that came from a repository, persisting the source URL and
    /// branch so another machine can re-clone it if the folder goes missing.
    pub fn add_with_repo(
        &self,
        folder_path: &str,
        name: &str,
        repo: &str,
        branch: Option<&str>,
    ) -> Result<WorkspaceRecord, String> {
        validate_repo_url(repo)?;
        if let Some(branch) = branch.filter(|branch| !branch.trim().is_empty()) {
            validate_branch_name(branch)?;
        }
        let mut record = self.add(folder_path, name)?;
        let mut registry = self.load();
        if let Some(stored) = registry
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == record.id)
        {
            stored.repo = Some(repo.trim().to_string()).filter(|repo| !repo.is_empty());
            stored.branch = branch
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_string);
            record.repo = stored.repo.clone();
            record.branch = stored.branch.clone();
        }
        self.save(&registry)?;
        Ok(record)
    }

    /// Registers the two canonical projects every harness has: the harness
    /// root itself (Main, [`HARNESS_WORKSPACE_ID`]) and the DFD folder under
    /// it ([`DFD_WORKSPACE_ID`], bound to the `dfd` agent). Idempotent: an
    /// existing record by canonical id has its path refreshed (the harness
    /// may have moved); an existing record pointing at the same folder under
    /// a different id is renamed to the canonical id. Returns the
    /// `(superseded_id, canonical_id)` pairs so the caller can rewrite
    /// stored references.
    pub fn ensure_canonical_projects(&self) -> Result<Vec<(String, String)>, String> {
        let mut superseded = Vec::new();
        let harness = std::path::absolute(&self.harness_root)
            .map_err(|error| format!("invalid harness path: {error}"))?;
        self.ensure_canonical_one(
            HARNESS_WORKSPACE_ID,
            HARNESS_WORKSPACE_NAME,
            &harness,
            None,
            &mut superseded,
        )?;
        let dfd_folder = self.harness_root.join(DFD_FOLDER);
        std::fs::create_dir_all(&dfd_folder)
            .map_err(|error| format!("failed to create DFD folder: {error}"))?;
        let dfd = std::path::absolute(&dfd_folder)
            .map_err(|error| format!("invalid DFD path: {error}"))?;
        self.ensure_canonical_one(
            DFD_WORKSPACE_ID,
            DFD_WORKSPACE_NAME,
            &dfd,
            Some("dfd"),
            &mut superseded,
        )?;
        Ok(superseded)
    }

    fn ensure_canonical_one(
        &self,
        id: &str,
        name: &str,
        path: &Path,
        agent_key: Option<&str>,
        superseded: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        let path_text = path.to_string_lossy().to_string();
        let key = normalize_path(&path_text);
        let mut registry = self.load();
        // Canonical records keep their absolute path (root/rel stay empty)
        // so a portable `%PROJECTS_ROOT%` resolution can never move them.
        if let Some(existing) = registry
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == id)
        {
            existing.path = path_text;
            existing.root = None;
            existing.rel = None;
            existing.agent_key = agent_key.map(str::to_string);
            self.save(&registry)?;
            return Ok(());
        }
        if let Some(existing) = registry
            .workspaces
            .iter_mut()
            .find(|workspace| normalize_path(&workspace.path) == key)
        {
            superseded.push((existing.id.clone(), id.to_string()));
            existing.id = id.to_string();
            existing.name = name.to_string();
            existing.path = path_text;
            existing.root = None;
            existing.rel = None;
            existing.agent_key = agent_key.map(str::to_string);
            self.save(&registry)?;
            return Ok(());
        }
        registry.workspaces.push(WorkspaceRecord {
            id: id.to_string(),
            name: name.to_string(),
            path: path_text,
            root: None,
            rel: None,
            repo: None,
            branch: None,
            agent_key: agent_key.map(str::to_string),
            added_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        });
        self.save(&registry)
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut registry = self.load();
        let before = registry.workspaces.len();
        registry.workspaces.retain(|workspace| workspace.id != id);
        if registry.workspaces.len() == before {
            return false;
        }
        self.save(&registry).is_ok()
    }

    /// The raw, un-resolved records exactly as stored (used by export).
    pub fn stored_records(&self) -> Vec<WorkspaceRecord> {
        self.load().workspaces
    }

    /// Insert-or-replace by id, preserving the id so chats, delegations and
    /// memory keep pointing at the same project on every machine. The path is
    /// resolved for this machine from `root`/`rel` when portable.
    pub fn upsert_record(&self, record: WorkspaceRecord) -> Result<WorkspaceRecord, String> {
        validate_workspace_id(&record.id)?;
        if let Some(repo) = record.repo.as_deref() {
            validate_repo_url(repo)?;
        }
        if let Some(branch) = record.branch.as_deref() {
            validate_branch_name(branch)?;
        }
        if let Some(rel) = record.rel.as_deref()
            && safe_relative_path(rel).is_none()
        {
            return Err(format!("invalid workspace relative path: {rel}"));
        }
        let mut registry = self.load();
        if let Some(stored) = registry
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == record.id)
        {
            *stored = record.clone();
        } else {
            registry.workspaces.push(record.clone());
        }
        self.save(&registry)?;
        Ok(resolve_record(record, &projects_root()))
    }
}

/// Splits an absolute path into a portable `(root token, relative)` pair when
/// it sits under the current projects root; otherwise returns `(None, None)`
/// and the record remains machine-specific.
fn portable_parts(path: &Path) -> (Option<String>, Option<String>) {
    let root = projects_root();
    let Ok(relative) = path.strip_prefix(&root) else {
        return (None, None);
    };
    let rel = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/");
    if rel.is_empty() {
        return (None, None);
    }
    (Some(PROJECTS_ROOT_TOKEN.to_string()), Some(rel))
}

/// Recomputes `path` from `root`/`rel` for the given projects root. Records
/// without portable fields keep their stored absolute path.
pub fn resolve_record(mut record: WorkspaceRecord, root: &Path) -> WorkspaceRecord {
    if record.root.as_deref() == Some(PROJECTS_ROOT_TOKEN)
        && let Some(rel) = record.rel.as_deref().filter(|rel| !rel.is_empty())
    {
        let joined = rel
            .split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part));
        record.path = joined.to_string_lossy().to_string();
    }
    record
}

/// Rewrites a stored record's absolute `path` so it points at `new_root`
/// when the old path lived under `old_root`. Used by import on boot.
pub fn rebase_record(
    mut record: WorkspaceRecord,
    old_root: &Path,
    new_root: &Path,
) -> WorkspaceRecord {
    let key = normalize_path(&record.path);
    let old = normalize_path(&old_root.to_string_lossy());
    if let Some(rest) = key.strip_prefix(&old) {
        let rest = rest.trim_start_matches('\\').trim_start_matches('/');
        let mut path = new_root.to_path_buf();
        for part in rest.split(['\\', '/']).filter(|part| !part.is_empty()) {
            path.push(part);
        }
        record.path = path.to_string_lossy().to_string();
        if record.root.is_none()
            && let (Some(token), Some(rel)) = portable_parts(&path)
        {
            record.root = Some(token);
            record.rel = Some(rel);
        }
    }
    record
}

fn normalize_path(path: &str) -> String {
    let path = path.trim();
    let absolute = std::path::absolute(Path::new(path)).unwrap_or_else(|_| PathBuf::from(path));
    absolute
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_find_and_remove_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let registry = WorkspaceRegistry::new(dir.path());

        let record = registry
            .add(project.to_string_lossy().as_ref(), "Project")
            .unwrap();
        assert_eq!(record.name, "Project");
        assert_eq!(registry.list().len(), 1);
        assert_eq!(
            registry
                .find_by_path(project.to_string_lossy().as_ref())
                .unwrap()
                .id,
            record.id
        );

        assert!(registry.remove(&record.id));
        assert!(registry.list().is_empty());
    }

    #[test]
    fn portable_record_resolves_against_new_root() {
        let record = WorkspaceRecord {
            id: "ws-1".to_string(),
            name: "coffee-shop".to_string(),
            path: r"D:\MyProject\coffee-shop".to_string(),
            root: Some(PROJECTS_ROOT_TOKEN.to_string()),
            rel: Some("coffee-shop".to_string()),
            repo: None,
            branch: None,
            agent_key: None,
            added_at: String::new(),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        };
        let resolved = resolve_record(record, Path::new("/srv/stark-projects"));
        let expected = Path::new("/srv/stark-projects")
            .join("coffee-shop")
            .to_string_lossy()
            .to_string();
        assert_eq!(resolved.path, expected);
    }

    #[test]
    fn rebase_rewrites_prefix_and_adds_portability() {
        let record = WorkspaceRecord {
            id: "ws-1".to_string(),
            name: "app".to_string(),
            path: r"D:\MyProject\app".to_string(),
            root: None,
            rel: None,
            repo: None,
            branch: None,
            agent_key: None,
            added_at: String::new(),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        };
        let rebased = rebase_record(
            record,
            Path::new(r"D:\MyProject"),
            Path::new("/srv/stark-projects"),
        );
        let expected = Path::new("/srv/stark-projects")
            .join("app")
            .to_string_lossy()
            .to_string();
        assert_eq!(rebased.path, expected);
    }

    #[test]
    fn absolute_paths_outside_the_root_stay_absolute() {
        let record = WorkspaceRecord {
            id: "ws-1".to_string(),
            name: "elsewhere".to_string(),
            path: r"D:\Other\app".to_string(),
            root: None,
            rel: None,
            repo: None,
            branch: None,
            agent_key: None,
            added_at: String::new(),
            icon_url_override: None,
            icon_color: None,
            commands_start: None,
            archived_at: None,
            updated_at: None,
        };
        let rebased = rebase_record(
            record,
            Path::new(r"D:\MyProject"),
            Path::new("/srv/stark-projects"),
        );
        assert_eq!(rebased.path, r"D:\Other\app");
    }

    #[test]
    fn repo_and_branch_validation_rejects_option_and_helper_injection() {
        assert!(validate_repo_url("https://github.com/owner/repo.git").is_ok());
        assert!(validate_repo_url("git@github.com:owner/repo.git").is_ok());
        assert!(validate_repo_url("https://[::1]/owner/repo.git").is_ok());
        assert!(validate_repo_url("--upload-pack=calc").is_err());
        assert!(validate_repo_url("ext::sh -c calc").is_err());
        assert!(validate_branch_name("feature/test").is_ok());
        assert!(validate_branch_name("--upload-pack=calc").is_err());
        assert!(validate_branch_name("bad branch").is_err());
    }

    #[test]
    fn relative_paths_cannot_escape_the_projects_root() {
        assert_eq!(
            safe_relative_path("app/demo"),
            Some(PathBuf::from("app/demo"))
        );
        assert!(safe_relative_path("../escape").is_none());
        assert!(safe_relative_path("app/../../escape").is_none());
        assert!(safe_relative_path("/absolute").is_none());
        assert!(safe_relative_path(r"C:\absolute").is_none());
        assert!(safe_relative_path("app\\demo").is_some());
    }

    #[test]
    fn workspace_ids_reject_path_separators() {
        assert!(validate_workspace_id("ws-1234").is_ok());
        assert!(validate_workspace_id("_general").is_ok());
        assert!(validate_workspace_id("../escape").is_err());
        assert!(validate_workspace_id("a/b").is_err());
        assert!(validate_workspace_id(r"a\b").is_err());
    }
}
