use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_BASELINE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BASELINE_FILES: usize = 20_000;
const MAX_LIST: usize = 100;
const SKIP_DIRS: [&str; 11] = [
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "venv",
    "venv312",
    ".venv",
    "__pycache__",
    ".deep_agents",
    "target",
    "dist",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileEntry {
    #[serde(default)]
    snapshot_id: Option<String>,
    #[serde(default)]
    before_sha: Option<String>,
    #[serde(default)]
    existed: bool,
    #[serde(default)]
    created: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    after_sha: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Manifest {
    run_id: String,
    chat_id: String,
    workspace_path: String,
    #[serde(default)]
    user_message_id: String,
    /// The durable inbox id for the opening prompt, when this run started from
    /// one. It becomes the user message id.
    #[serde(default)]
    prompt_id: String,
    created_at: i64,
    #[serde(default)]
    files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotGroup {
    pub run_id: String,
    pub created_at: i64,
    pub files: Vec<serde_json::Value>,
    pub total_size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub conflicts: Vec<String>,
    pub runs: Vec<String>,
}

impl RestoreReport {
    pub fn ok(&self) -> bool {
        self.conflicts.is_empty()
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": self.ok(),
            "restored": self.restored,
            "removed": self.removed,
            "conflicts": self.conflicts,
            "runs": self.runs,
        })
    }
}

pub struct Checkpoint {
    workspace: PathBuf,
    run_id: String,
    dir: PathBuf,
    manifest: Mutex<Manifest>,
}

impl Checkpoint {
    /// Generate the run identity without creating a snapshot directory. Run
    /// admission uses this so a rejected claim does not leave an orphan
    /// checkpoint, and the accepted run keeps the same ID throughout.
    pub fn next_run_id() -> String {
        format!(
            "run-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            &Uuid::new_v4().simple().to_string()[..8]
        )
    }

    pub fn begin(chat_id: impl Into<String>, workspace: impl Into<PathBuf>) -> Arc<Self> {
        Self::begin_with_run_id(chat_id, workspace, Self::next_run_id())
    }

    pub fn begin_with_run_id(
        chat_id: impl Into<String>,
        workspace: impl Into<PathBuf>,
        run_id: impl Into<String>,
    ) -> Arc<Self> {
        let chat_id = chat_id.into();
        let workspace = workspace.into();
        let run_id = run_id.into();
        let dir = workspace
            .join(".deep_agents")
            .join("snapshots")
            .join(&chat_id)
            .join(&run_id);
        let manifest = Manifest {
            run_id: run_id.clone(),
            chat_id: chat_id.clone(),
            workspace_path: workspace.to_string_lossy().to_string(),
            user_message_id: String::new(),
            prompt_id: String::new(),
            created_at: chrono::Utc::now().timestamp_millis(),
            files: BTreeMap::new(),
        };
        let checkpoint = Arc::new(Self {
            workspace,
            run_id,
            dir,
            manifest: Mutex::new(manifest),
        });
        checkpoint.save();
        checkpoint
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn set_user_message(&self, message_id: &str) {
        if let Ok(mut manifest) = self.manifest.lock() {
            manifest.user_message_id = message_id.to_string();
        }
        self.save();
    }

    /// Remember the inbox row that opened this run. `run_agent` uses it as the
    /// user message id and marks the row delivered in the same transaction.
    pub fn set_prompt_id(&self, prompt_id: &str) {
        if let Ok(mut manifest) = self.manifest.lock() {
            manifest.prompt_id = prompt_id.to_string();
        }
        self.save();
    }

    pub fn prompt_id(&self) -> Option<String> {
        self.manifest
            .lock()
            .ok()
            .map(|manifest| manifest.prompt_id.clone())
            .filter(|id| !id.is_empty())
    }

    pub fn snapshot_file(&self, path: &Path) {
        let Ok(root) = std::path::absolute(&self.workspace) else {
            return;
        };
        let Ok(absolute) = std::path::absolute(path) else {
            return;
        };
        let Ok(relative) = absolute.strip_prefix(&root) else {
            return;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative.is_empty() {
            return;
        }

        let mut manifest = match self.manifest.lock() {
            Ok(manifest) => manifest,
            Err(_) => return,
        };
        if manifest.files.contains_key(&relative) {
            return;
        }

        if !absolute.is_file() {
            manifest.files.insert(
                relative,
                FileEntry {
                    created: true,
                    existed: false,
                    ..FileEntry::default()
                },
            );
            drop(manifest);
            self.save();
            return;
        }

        let Ok(metadata) = absolute.metadata() else {
            return;
        };
        if metadata.len() > MAX_FILE_BYTES {
            return;
        }
        let Ok(bytes) = std::fs::read(&absolute) else {
            return;
        };
        let snapshot_id = format!("snap-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let safe_name = relative.replace('/', "__").replace(':', "_");
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        if std::fs::write(self.dir.join(format!("{safe_name}.snap")), &bytes).is_err() {
            return;
        }
        manifest.files.insert(
            relative,
            FileEntry {
                snapshot_id: Some(snapshot_id),
                before_sha: Some(sha(&bytes)),
                existed: true,
                created: false,
                size: bytes.len() as u64,
                after_sha: None,
            },
        );
        drop(manifest);
        self.save();
    }

    pub fn snapshot_all(&self) {
        let Ok(root) = std::path::absolute(&self.workspace) else {
            return;
        };
        let mut files = Vec::new();
        collect_files(&root, &root, 0, &mut files);
        let mut count = 0usize;
        let mut total = 0u64;
        for (_, path) in files {
            if count >= MAX_BASELINE_FILES || total >= MAX_BASELINE_BYTES {
                break;
            }
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if metadata.len() > MAX_FILE_BYTES {
                continue;
            }
            total = total.saturating_add(metadata.len());
            count += 1;
            self.snapshot_file(&path);
        }
    }

    pub fn snapshot_patch(&self, patch: &str) {
        for line in patch.lines() {
            let path = line
                .strip_prefix("*** Update File: ")
                .or_else(|| line.strip_prefix("*** Add File: "))
                .or_else(|| line.strip_prefix("*** Delete File: "));
            let Some(path) = path else {
                continue;
            };
            let path = path.trim();
            if path.is_empty() {
                continue;
            }
            self.snapshot_file(&self.workspace.join(path));
        }
    }

    pub fn finalize(&self) {
        let Ok(mut manifest) = self.manifest.lock() else {
            return;
        };
        let mut unchanged = Vec::new();
        for (relative, entry) in &mut manifest.files {
            let target = self.workspace.join(relative);
            let after_bytes = if target.is_file() {
                std::fs::read(&target).ok()
            } else {
                None
            };
            entry.after_sha = after_bytes.as_ref().map(|bytes| sha(bytes));
            // Record the after-content blob so turn diffs can compare
            // end states without relying on later working-copy content
            // (upstream compares recorded snapshot trees).
            if let Some(bytes) = &after_bytes
                && (entry.created || entry.after_sha.as_deref() != entry.before_sha.as_deref())
            {
                let safe_name = relative.replace('/', "__").replace(':', "_");
                if std::fs::create_dir_all(&self.dir).is_ok() {
                    let _ = std::fs::write(self.dir.join(format!("{safe_name}.after")), bytes);
                }
            }
            if entry.created {
                continue;
            }
            if let Some(after) = entry.after_sha.as_deref()
                && let Some(snapshot_id) = entry.snapshot_id.as_deref()
            {
                let safe_name = relative.replace('/', "__").replace(':', "_");
                let snapshot = self.dir.join(format!("{safe_name}.snap"));
                if std::fs::read(&snapshot)
                    .ok()
                    .map(|bytes| sha(&bytes))
                    .as_deref()
                    == Some(after)
                {
                    unchanged.push((relative.clone(), safe_name, snapshot_id.to_string()));
                }
            }
        }
        for (relative, safe_name, _) in unchanged {
            manifest.files.remove(&relative);
            let _ = std::fs::remove_file(self.dir.join(format!("{safe_name}.snap")));
        }
        drop(manifest);
        self.save();
    }

    fn save(&self) {
        let Ok(manifest) = self.manifest.lock() else {
            return;
        };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(&*manifest) {
            let _ = std::fs::write(self.dir.join("manifest.json"), text);
        }
    }

    fn runs_dir(workspace: &Path, chat_id: &str) -> PathBuf {
        workspace
            .join(".deep_agents")
            .join("snapshots")
            .join(chat_id)
    }

    fn load(workspace: &Path, chat_id: &str, run_id: &str) -> Option<Manifest> {
        let path = Self::runs_dir(workspace, chat_id)
            .join(run_id)
            .join("manifest.json");
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn load_all(workspace: &Path, chat_id: &str) -> Vec<Manifest> {
        let dir = Self::runs_dir(workspace, chat_id);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut manifests = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path().join("manifest.json");
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(manifest) = serde_json::from_str::<Manifest>(&text)
            {
                manifests.push(manifest);
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.created_at));
        manifests
    }

    pub fn list(workspace: &Path, chat_id: &str, limit: usize) -> Vec<SnapshotGroup> {
        let mut groups = Vec::new();
        for manifest in Self::load_all(workspace, chat_id)
            .into_iter()
            .take(limit.min(MAX_LIST))
        {
            let mut files = Vec::new();
            let mut total_size = 0;
            for (path, entry) in manifest.files {
                if entry.snapshot_id.is_none() {
                    continue;
                }
                total_size += entry.size;
                files.push(serde_json::json!({"path": path, "size": entry.size}));
            }
            if !files.is_empty() {
                groups.push(SnapshotGroup {
                    run_id: manifest.run_id,
                    created_at: manifest.created_at,
                    files,
                    total_size,
                });
            }
        }
        groups
    }

    pub fn inspect_snapshot(
        workspace: &Path,
        chat_id: &str,
        snapshot_id: &str,
    ) -> Option<(String, bool)> {
        for manifest in Self::load_all(workspace, chat_id) {
            for (relative, entry) in manifest.files {
                if entry.snapshot_id.as_deref() != Some(snapshot_id) {
                    continue;
                }
                let target = safe_target(workspace, &relative);
                let current_sha = target.as_ref().and_then(|target| {
                    target
                        .is_file()
                        .then(|| std::fs::read(target).ok().map(|bytes| sha(&bytes)))
                        .flatten()
                });
                let conflicts = target.as_ref().is_some_and(|target| target.is_file())
                    && entry.before_sha.as_deref() != current_sha.as_deref();
                return Some((relative, conflicts));
            }
        }
        None
    }

    pub fn restore_snapshot(workspace: &Path, chat_id: &str, snapshot_id: &str) -> (bool, String) {
        for manifest in Self::load_all(workspace, chat_id) {
            for (relative, entry) in manifest.files {
                if entry.snapshot_id.as_deref() != Some(snapshot_id) {
                    continue;
                }
                return Self::restore_entry(
                    workspace,
                    chat_id,
                    &manifest.run_id,
                    &relative,
                    &entry,
                );
            }
        }
        (false, format!("snapshot {snapshot_id} not found"))
    }

    pub fn restore_run_any(workspace: &Path, run_id: &str) -> Option<(bool, Vec<String>)> {
        if run_id.is_empty()
            || run_id.chars().any(|character| {
                !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
            })
        {
            return None;
        }
        let dir = workspace.join(".deep_agents").join("snapshots");
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let chat_id = entry.file_name().to_string_lossy().to_string();
            if entry.path().join(run_id).join("manifest.json").is_file() {
                return Some(Self::restore_run(workspace, &chat_id, run_id));
            }
        }
        None
    }

    pub fn restore_run(workspace: &Path, chat_id: &str, run_id: &str) -> (bool, Vec<String>) {
        let Some(manifest) = Self::load(workspace, chat_id, run_id) else {
            return (false, vec!["run not found".to_string()]);
        };
        let mut messages = Vec::new();
        let mut ok = true;
        for (relative, entry) in manifest.files {
            if entry.snapshot_id.is_some() || entry.created {
                let (success, message) =
                    Self::restore_entry(workspace, chat_id, &manifest.run_id, &relative, &entry);
                messages.push(message);
                ok &= success;
            }
        }
        (ok, messages)
    }

    pub fn restore_for_messages(
        workspace: &Path,
        chat_id: &str,
        message_ids: &[String],
        force: bool,
    ) -> RestoreReport {
        let wanted: std::collections::HashSet<&str> =
            message_ids.iter().map(String::as_str).collect();
        let mut report = RestoreReport::default();
        for manifest in Self::load_all(workspace, chat_id) {
            if !wanted.contains(manifest.user_message_id.as_str()) {
                continue;
            }
            report.runs.push(manifest.run_id.clone());
            for (relative, entry) in manifest.files {
                let Some(target) = safe_target(workspace, &relative) else {
                    report
                        .conflicts
                        .push(format!("{relative}: outside workspace"));
                    continue;
                };
                let current_sha = target
                    .is_file()
                    .then(|| std::fs::read(&target).ok().map(|bytes| sha(&bytes)))
                    .flatten();
                if !force
                    && let Some(expected) = entry.after_sha.as_deref()
                    && current_sha.as_deref() != Some(expected)
                {
                    report
                        .conflicts
                        .push(format!("{relative}: changed since the run"));
                    continue;
                }
                if entry.created {
                    if target.is_file() && std::fs::remove_file(&target).is_ok() {
                        report.removed.push(relative);
                    }
                    continue;
                }
                if entry.snapshot_id.is_some() {
                    let (ok, _) = Self::restore_entry(
                        workspace,
                        chat_id,
                        &manifest.run_id,
                        &relative,
                        &entry,
                    );
                    if ok {
                        report.restored.push(relative);
                    } else {
                        report.conflicts.push(format!("{relative}: restore failed"));
                    }
                } else {
                    report
                        .conflicts
                        .push(format!("{relative}: no snapshot (shell/untracked change)"));
                }
            }
        }
        report
    }

    fn restore_entry(
        workspace: &Path,
        chat_id: &str,
        run_id: &str,
        relative: &str,
        entry: &FileEntry,
    ) -> (bool, String) {
        if entry.snapshot_id.is_none() {
            return (false, format!("{relative}: no snapshot"));
        }
        let Some(target) = safe_target(workspace, relative) else {
            return (false, format!("{relative}: outside workspace"));
        };
        let safe_name = relative.replace('/', "__").replace(':', "_");
        let snapshot = Self::runs_dir(workspace, chat_id)
            .join(run_id)
            .join(format!("{safe_name}.snap"));
        let Ok(bytes) = std::fs::read(&snapshot) else {
            return (false, format!("{relative}: snapshot file missing"));
        };
        if let Some(parent) = target.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return (false, format!("{relative}: could not create directory"));
        }
        match std::fs::write(&target, bytes) {
            Ok(()) => (true, format!("restored {relative}")),
            Err(error) => (false, format!("{relative}: {error}")),
        }
    }

    // -- Session diff / staged-revert support -------------------------

    /// One run's identity for turn-range computation, oldest first.
    pub fn ordered_runs(workspace: &Path, chat_id: &str) -> Vec<(String, String, i64)> {
        let mut runs: Vec<(String, String, i64)> = Self::load_all(workspace, chat_id)
            .into_iter()
            .map(|manifest| {
                (
                    manifest.run_id,
                    manifest.user_message_id,
                    manifest.created_at,
                )
            })
            .collect();
        runs.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        runs
    }

    /// Files a run touched (relative paths).
    pub fn tracked_files(workspace: &Path, chat_id: &str, run_id: &str) -> Vec<String> {
        Self::load(workspace, chat_id, run_id)
            .map(|manifest| manifest.files.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Content before the run: `None` = file untracked by this run;
    /// `Some(None)` = absent before; `Some(Some(bytes))` = present.
    pub fn file_before(
        workspace: &Path,
        chat_id: &str,
        run_id: &str,
        relative: &str,
    ) -> Option<Option<Vec<u8>>> {
        let manifest = Self::load(workspace, chat_id, run_id)?;
        let entry = manifest.files.get(relative)?;
        if entry.created || !entry.existed {
            return Some(None);
        }
        let safe_name = relative.replace('/', "__").replace(':', "_");
        let path = Self::runs_dir(workspace, chat_id)
            .join(run_id)
            .join(format!("{safe_name}.snap"));
        Some(std::fs::read(path).ok())
    }

    /// Content after the run (recorded at finalize; manifests from
    /// before after-blobs existed fall back to the working copy at
    /// read time in callers). Same Option shape as `file_before`.
    pub fn file_after(
        workspace: &Path,
        chat_id: &str,
        run_id: &str,
        relative: &str,
    ) -> Option<Option<Vec<u8>>> {
        let manifest = Self::load(workspace, chat_id, run_id)?;
        let entry = manifest.files.get(relative)?;
        if entry.after_sha.is_none() {
            return Some(None);
        }
        let safe_name = relative.replace('/', "__").replace(':', "_");
        let path = Self::runs_dir(workspace, chat_id)
            .join(run_id)
            .join(format!("{safe_name}.after"));
        Some(std::fs::read(path).ok())
    }

    fn revert_dir(workspace: &Path, chat_id: &str) -> PathBuf {
        Self::runs_dir(workspace, chat_id).join("revert-staging")
    }

    /// Captures current contents of `files` into the revert staging
    /// area (first capture wins per file, mirroring the upstream
    /// single original snapshot tree reused across re-stages).
    pub fn staging_capture(workspace: &Path, chat_id: &str, files: &[String]) {
        let dir = Self::revert_dir(workspace, chat_id);
        let _ = std::fs::create_dir_all(&dir);
        let manifest_path = dir.join("manifest.json");
        let mut staged: BTreeMap<String, bool> = std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut changed = false;
        for relative in files {
            if staged.contains_key(relative) {
                continue;
            }
            let Some(target) = safe_target(workspace, relative) else {
                continue;
            };
            let exists = target.is_file();
            if exists && let Ok(bytes) = std::fs::read(&target) {
                let safe_name = relative.replace('/', "__").replace(':', "_");
                if std::fs::write(dir.join(format!("{safe_name}.orig")), &bytes).is_ok() {
                    staged.insert(relative.clone(), true);
                    changed = true;
                }
            } else {
                staged.insert(relative.clone(), false);
                changed = true;
            }
        }
        if changed && let Ok(text) = serde_json::to_string_pretty(&staged) {
            let _ = std::fs::write(&manifest_path, text);
        }
    }

    /// Staged original contents: rel -> Some(bytes) present at capture,
    /// None absent at capture.
    pub fn staging_contents(workspace: &Path, chat_id: &str) -> BTreeMap<String, Option<Vec<u8>>> {
        let dir = Self::revert_dir(workspace, chat_id);
        let Ok(text) = std::fs::read_to_string(dir.join("manifest.json")) else {
            return BTreeMap::new();
        };
        let Ok(staged) = serde_json::from_str::<BTreeMap<String, bool>>(&text) else {
            return BTreeMap::new();
        };
        staged
            .into_iter()
            .map(|(relative, existed)| {
                if !existed {
                    return (relative, None);
                }
                let safe_name = relative.replace('/', "__").replace(':', "_");
                (
                    relative,
                    std::fs::read(dir.join(format!("{safe_name}.orig"))).ok(),
                )
            })
            .collect()
    }

    /// Drops the revert staging area.
    pub fn staging_clear(workspace: &Path, chat_id: &str) {
        let _ = std::fs::remove_dir_all(Self::revert_dir(workspace, chat_id));
    }

    /// Writes (or deletes, when `content` is `None`) one workspace file.
    pub fn write_workspace_file(workspace: &Path, relative: &str, content: Option<&[u8]>) -> bool {
        let Some(target) = safe_target(workspace, relative) else {
            return false;
        };
        match content {
            None => target.is_file() && std::fs::remove_file(&target).is_ok(),
            Some(bytes) => {
                if let Some(parent) = target.parent()
                    && std::fs::create_dir_all(parent).is_err()
                {
                    return false;
                }
                std::fs::write(&target, bytes).is_ok()
            }
        }
    }

    /// Current workspace file content, if present.
    pub fn read_workspace_file(workspace: &Path, relative: &str) -> Option<Vec<u8>> {
        let target = safe_target(workspace, relative)?;
        target
            .is_file()
            .then(|| std::fs::read(&target).ok())
            .flatten()
    }
}

fn collect_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 64 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            collect_files(root, &path, depth + 1, out);
        } else if metadata.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            out.push((relative.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

fn sha(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn safe_target(workspace: &Path, relative: &str) -> Option<PathBuf> {
    let root = std::path::absolute(workspace).ok()?;
    let target = std::path::absolute(root.join(relative)).ok()?;
    target.starts_with(&root).then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_and_restores_file_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u1");
        checkpoint.snapshot_file(&file);
        std::fs::write(&file, "after").unwrap();
        checkpoint.finalize();

        let groups = Checkpoint::list(dir.path(), "chat", 100);
        assert_eq!(groups.len(), 1);
        let snapshot_id = {
            let manifest = Checkpoint::load(dir.path(), "chat", checkpoint.run_id()).unwrap();
            manifest.files["a.txt"].snapshot_id.clone().unwrap()
        };
        let (ok, _) = Checkpoint::restore_snapshot(dir.path(), "chat", &snapshot_id);
        assert!(ok);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
    }

    #[test]
    fn after_blobs_and_revert_staging_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u1");
        checkpoint.snapshot_file(&file);
        std::fs::write(&file, "after").unwrap();
        let new_file = dir.path().join("b.txt");
        checkpoint.snapshot_file(&new_file);
        std::fs::write(&new_file, "created").unwrap();
        checkpoint.finalize();

        let run = checkpoint.run_id().to_string();
        assert_eq!(
            Checkpoint::file_before(dir.path(), "chat", &run, "a.txt"),
            Some(Some(b"before".to_vec()))
        );
        assert_eq!(
            Checkpoint::file_after(dir.path(), "chat", &run, "a.txt"),
            Some(Some(b"after".to_vec()))
        );
        assert_eq!(
            Checkpoint::file_before(dir.path(), "chat", &run, "b.txt"),
            Some(None)
        );
        assert_eq!(
            Checkpoint::file_after(dir.path(), "chat", &run, "b.txt"),
            Some(Some(b"created".to_vec()))
        );
        assert_eq!(
            Checkpoint::file_before(dir.path(), "chat", &run, "c.txt"),
            None
        );

        // Revert staging: first capture wins.
        Checkpoint::staging_capture(dir.path(), "chat", &["a.txt".to_string()]);
        std::fs::write(&file, "changed-again").unwrap();
        Checkpoint::staging_capture(dir.path(), "chat", &["a.txt".to_string()]);
        let staged = Checkpoint::staging_contents(dir.path(), "chat");
        assert_eq!(staged["a.txt"], Some(b"after".to_vec()));
        assert!(Checkpoint::write_workspace_file(
            dir.path(),
            "a.txt",
            staged["a.txt"].as_deref()
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
        assert!(Checkpoint::write_workspace_file(dir.path(), "b.txt", None));
        assert!(!new_file.exists());
        Checkpoint::staging_clear(dir.path(), "chat");
        assert!(Checkpoint::staging_contents(dir.path(), "chat").is_empty());
    }

    #[test]
    fn reports_snapshot_conflicts_and_force_restores() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u5");
        checkpoint.snapshot_file(&file);
        std::fs::write(&file, "after").unwrap();
        checkpoint.finalize();

        let snapshot_id = {
            let manifest = Checkpoint::load(dir.path(), "chat", checkpoint.run_id()).unwrap();
            manifest.files["a.txt"].snapshot_id.clone().unwrap()
        };
        let (path, conflicts) =
            Checkpoint::inspect_snapshot(dir.path(), "chat", &snapshot_id).unwrap();
        assert_eq!(path, "a.txt");
        assert!(conflicts);
        let (ok, _) = Checkpoint::restore_snapshot(dir.path(), "chat", &snapshot_id);
        assert!(ok);
        let (_, conflicts) =
            Checkpoint::inspect_snapshot(dir.path(), "chat", &snapshot_id).unwrap();
        assert!(!conflicts);
    }

    #[test]
    fn snapshot_all_captures_shell_changes_and_prunes_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let changed = dir.path().join("src").join("changed.txt");
        let deleted = dir.path().join("deleted.txt");
        std::fs::write(&changed, "before").unwrap();
        std::fs::write(&deleted, "gone soon").unwrap();
        std::fs::write(dir.path().join("same.txt"), "same").unwrap();

        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u4");
        checkpoint.snapshot_all();
        std::fs::write(&changed, "after").unwrap();
        std::fs::remove_file(&deleted).unwrap();
        checkpoint.finalize();

        let groups = Checkpoint::list(dir.path(), "chat", 10);
        assert_eq!(groups.len(), 1);
        let paths: Vec<&str> = groups[0]
            .files
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"src/changed.txt"));
        assert!(paths.contains(&"deleted.txt"));
        assert!(!paths.contains(&"same.txt"));

        let report =
            Checkpoint::restore_for_messages(dir.path(), "chat", &["u4".to_string()], false);
        assert!(report.ok(), "{report:?}");
        assert_eq!(std::fs::read_to_string(&changed).unwrap(), "before");
        assert_eq!(std::fs::read_to_string(&deleted).unwrap(), "gone soon");
    }

    #[test]
    fn restores_a_run_without_chat_id() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u3");
        checkpoint.snapshot_file(&file);
        std::fs::write(&file, "after").unwrap();
        checkpoint.finalize();

        let (ok, messages) = Checkpoint::restore_run_any(dir.path(), checkpoint.run_id()).unwrap();
        assert!(ok, "{messages:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
    }

    #[test]
    fn removes_created_files_on_checkpoint_restore() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.txt");
        let checkpoint = Checkpoint::begin("chat", dir.path());
        checkpoint.set_user_message("u2");
        checkpoint.snapshot_file(&file);
        std::fs::write(&file, "created").unwrap();
        checkpoint.finalize();

        let report =
            Checkpoint::restore_for_messages(dir.path(), "chat", &["u2".to_string()], false);
        assert!(report.ok(), "{:?}", report);
        assert_eq!(report.removed, vec!["new.txt"]);
        assert!(!file.exists());
    }
}
