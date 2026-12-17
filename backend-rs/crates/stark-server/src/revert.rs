//! Session revert (stage/clear/commit) and turn diff — ports of
//! upstream `packages/core/src/session/revert.ts`, `diff.ts`, and
//! the projector's committed arm (MIT, OpenCode authors).
//!
//! Stark mapping: upstream snapshot trees become checkpoint run
//! manifests (`stark_tools::Checkpoint`): a run's `before` blobs are
//! its steps' start states and `after` blobs its end states. Turns
//! use legacy semantics (turn-ranging ignores the durable idle
//! rollout records Stark does write): a user message's turn spans
//! until the next user message. DIVERGES FROM
//! vendor/opencode (packages/core/src/session/diff.ts): steered
//! prompts form their own turns instead of joining the busy turn,
//! there are no location switches to span, and the committed arm
//! skips instruction-state rewind and REPL release (no seq-keyed
//! equivalents in Stark) while releasing blob refs from the
//! boundary via `release_blob_refs_from`.

use super::*;

use std::collections::{BTreeMap, HashSet};

use stark_tools::Checkpoint;

const MAX_TOTAL_PATCH_BYTES: usize = 10_000_000;
/// Upstream `PATCH_CONTEXT_LINES` (effectively full-file patches).
pub const FULL_CONTEXT: usize = usize::MAX / 2;

#[derive(Debug, Clone)]
pub struct FileDiff {
    pub file: String,
    pub patch: String,
    pub additions: usize,
    pub deletions: usize,
    pub status: &'static str,
}

impl FileDiff {
    pub fn json(&self) -> Value {
        json!({
            "file": self.file,
            "patch": self.patch,
            "additions": self.additions,
            "deletions": self.deletions,
            "status": self.status,
        })
    }
}

#[derive(Debug)]
pub enum RevertError {
    SessionNotFound(String),
    MessageNotFound {
        session_id: String,
        message_id: String,
    },
    Busy(String),
    /// Upstream `TurnRangeError` (field-tagged validation failure).
    TurnRange {
        field: &'static str,
        message: String,
    },
    Invalid(String),
}

impl std::fmt::Display for RevertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RevertError::SessionNotFound(id) => write!(f, "session not found: {id}"),
            RevertError::MessageNotFound {
                session_id,
                message_id,
            } => write!(f, "message {message_id} not found in session {session_id}"),
            RevertError::Busy(id) => write!(f, "session {id} is busy"),
            RevertError::TurnRange { message, .. } => write!(f, "{message}"),
            RevertError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

fn busy(state: &ServerState, chat_id: &str) -> bool {
    state.runs.is_running(chat_id) || stark_core::child_run_active(chat_id)
}

async fn workspace_of_chat(state: &ServerState, chat_id: &str) -> PathBuf {
    match state.store.get_chat(chat_id).await {
        Ok(Some(chat)) => {
            let path = chat
                .get("workspacePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            if path.is_empty() {
                state.harness_root.clone()
            } else {
                PathBuf::from(path)
            }
        }
        _ => state.harness_root.clone(),
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8000)];
    probe.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// One file's structured diff (upstream git tree diff chunk):
/// `diff --git` header + mode line + unified body; binary files
/// carry an empty patch and zero counts (git numstat `-`).
fn file_diff(
    file: &str,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    context: usize,
) -> Option<FileDiff> {
    if before.is_none() && after.is_none() {
        return None;
    }
    if let (Some(a), Some(b)) = (before, after)
        && a == b
    {
        return None;
    }
    let status = match (before, after) {
        (None, Some(_)) => "added",
        (Some(_), None) => "deleted",
        _ => "modified",
    };
    let binary = before.is_some_and(is_binary) || after.is_some_and(is_binary);
    if binary {
        return Some(FileDiff {
            file: file.to_string(),
            patch: String::new(),
            additions: 0,
            deletions: 0,
            status,
        });
    }
    let before_text = before.map(|b| String::from_utf8_lossy(b).into_owned());
    let after_text = after.map(|b| String::from_utf8_lossy(b).into_owned());
    let radius = context.min(
        before_text
            .as_ref()
            .map(|t| t.lines().count())
            .unwrap_or(0)
            .max(after_text.as_ref().map(|t| t.lines().count()).unwrap_or(0)),
    );
    let diff = similar::TextDiff::from_lines(
        before_text.as_deref().unwrap_or(""),
        after_text.as_deref().unwrap_or(""),
    );
    let old_name = if before.is_none() {
        "/dev/null".to_string()
    } else {
        format!("a/{file}")
    };
    let new_name = if after.is_none() {
        "/dev/null".to_string()
    } else {
        format!("b/{file}")
    };
    let unified = format!(
        "{}",
        diff.unified_diff()
            .context_radius(radius)
            .header(&old_name, &new_name)
    );
    let (mut additions, mut deletions) = (0usize, 0usize);
    for line in unified.lines() {
        if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
        }
    }
    let mode_line = match status {
        "added" => "new file mode 100644\n",
        "deleted" => "deleted file mode 100644\n",
        _ => "",
    };
    Some(FileDiff {
        file: file.to_string(),
        patch: format!("diff --git a/{file} b/{file}\n{mode_line}{unified}"),
        additions,
        deletions,
        status,
    })
}

/// Applies the upstream total-patch budget: entries past the budget
/// keep their counts but get the minimal empty patch.
fn apply_patch_budget(diffs: &mut [FileDiff]) {
    let mut budget = MAX_TOTAL_PATCH_BYTES;
    for diff in diffs.iter_mut() {
        if diff.patch.is_empty() {
            continue;
        }
        if diff.patch.len() > budget {
            diff.patch = format!("--- {}\n+++ {}\n@@ -0,0 +0,0 @@\n", diff.file, diff.file);
            budget = 0;
        } else {
            budget -= diff.patch.len();
        }
    }
}

struct TurnState {
    before: BTreeMap<String, Option<Vec<u8>>>,
    after: BTreeMap<String, Option<Vec<u8>>>,
}

/// Collects first-before / last-after contents over runs whose
/// opening user message lies in `user_ids`.
fn turn_state(workspace: &std::path::Path, chat_id: &str, user_ids: &HashSet<String>) -> TurnState {
    let mut state = TurnState {
        before: BTreeMap::new(),
        after: BTreeMap::new(),
    };
    for (run_id, user_message_id, _created) in Checkpoint::ordered_runs(workspace, chat_id) {
        if !user_ids.contains(&user_message_id) {
            continue;
        }
        for file in Checkpoint::tracked_files(workspace, chat_id, &run_id) {
            state.before.entry(file.clone()).or_insert_with(|| {
                Checkpoint::file_before(workspace, chat_id, &run_id, &file).flatten()
            });
            let after = match Checkpoint::file_after(workspace, chat_id, &run_id, &file) {
                Some(Some(bytes)) => Some(bytes),
                // No recorded after-blob (pre-extension manifest or a
                // still-running final step): the working copy is the
                // end state, as upstream captures it for active steps.
                _ => Checkpoint::read_workspace_file(workspace, &file),
            };
            state.after.insert(file, after);
        }
    }
    state
}

/// `GET /api/session/:id/diff` (upstream `SessionDiff.turn`).
pub async fn turn_diff(
    state: &ServerState,
    chat_id: &str,
    from: Option<&str>,
    to: Option<&str>,
    context: Option<usize>,
) -> Result<Vec<FileDiff>, RevertError> {
    let stubs = state
        .store
        .ordered_message_stubs(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    if stubs.is_empty() {
        return Ok(Vec::new());
    }
    let users: Vec<(usize, String)> = stubs
        .iter()
        .enumerate()
        .filter(|(_, (_, role, _))| role == "user")
        .map(|(index, (id, _, _))| (index, id.clone()))
        .collect();
    let resolve = |field: &'static str, id: &str| -> Result<usize, RevertError> {
        let Some(position) = stubs.iter().position(|(mid, _, _)| mid == id) else {
            return Err(RevertError::MessageNotFound {
                session_id: chat_id.to_string(),
                message_id: id.to_string(),
            });
        };
        if stubs[position].1 != "user" {
            return Err(RevertError::TurnRange {
                field,
                message: format!("Message {id} is not a user message"),
            });
        }
        Ok(position)
    };
    let anchor = match from {
        Some(id) => resolve("from", id)?,
        None => match users.last() {
            Some((index, _)) => *index,
            None => return Ok(Vec::new()),
        },
    };
    let last = match to {
        Some(id) => resolve("to", id)?,
        None => anchor,
    };
    if last < anchor {
        return Err(RevertError::TurnRange {
            field: "to",
            message: format!("Message {} precedes {}", stubs[last].0, stubs[anchor].0),
        });
    }
    let range_ids: HashSet<String> = users
        .iter()
        .filter(|(index, _)| *index >= anchor && *index <= last)
        .map(|(_, id)| id.clone())
        .collect();
    if range_ids.is_empty() {
        return Ok(Vec::new());
    }
    let workspace = workspace_of_chat(state, chat_id).await;
    let collected = turn_state(&workspace, chat_id, &range_ids);
    let context = context.unwrap_or(FULL_CONTEXT);
    let mut diffs: Vec<FileDiff> = collected
        .before
        .keys()
        .chain(collected.after.keys())
        .collect::<HashSet<&String>>()
        .into_iter()
        .filter_map(|file| {
            file_diff(
                file,
                collected.before.get(file).and_then(Option::as_deref),
                collected.after.get(file).and_then(Option::as_deref),
                context,
            )
        })
        .collect();
    diffs.sort_by(|a, b| a.file.cmp(&b.file));
    apply_patch_budget(&mut diffs);
    Ok(diffs)
}

/// Upstream revert `plan`: per file changed after the boundary, the
/// content from the first later step's start state.
fn revert_plan(
    workspace: &std::path::Path,
    chat_id: &str,
    stubs: &[(String, String, String)],
    boundary_index: usize,
) -> BTreeMap<String, Option<Vec<u8>>> {
    let later_users: HashSet<String> = stubs
        .iter()
        .enumerate()
        .filter(|(index, (_, role, _))| *index > boundary_index && role == "user")
        .map(|(_, (id, _, _))| id.clone())
        .collect();
    let mut plan: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    for (run_id, user_message_id, _created) in Checkpoint::ordered_runs(workspace, chat_id) {
        if !later_users.contains(&user_message_id) {
            continue;
        }
        for file in Checkpoint::tracked_files(workspace, chat_id, &run_id) {
            plan.entry(file.clone()).or_insert_with(|| {
                Checkpoint::file_before(workspace, chat_id, &run_id, &file).flatten()
            });
        }
    }
    plan
}

fn existing_files(revert: &Value) -> Vec<String> {
    revert
        .get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.get("file").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `POST /api/session/:id/revert/stage` (upstream `SessionRevert.stage`).
pub async fn stage_revert(
    state: &ServerState,
    chat_id: &str,
    message_id: &str,
    apply_files: bool,
) -> Result<Value, RevertError> {
    let chat = state
        .store
        .get_chat(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?
        .ok_or_else(|| RevertError::SessionNotFound(chat_id.to_string()))?;
    let _ = chat;
    if busy(state, chat_id) {
        return Err(RevertError::Busy(chat_id.to_string()));
    }
    let stubs = state
        .store
        .ordered_message_stubs(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    let Some(boundary_index) = stubs.iter().position(|(id, _, _)| id == message_id) else {
        return Err(RevertError::MessageNotFound {
            session_id: chat_id.to_string(),
            message_id: message_id.to_string(),
        });
    };
    let workspace = workspace_of_chat(state, chat_id).await;
    let existing = state
        .store
        .get_revert(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    let plan = revert_plan(&workspace, chat_id, &stubs, boundary_index);
    // Restore map: previously staged files go back to the captured
    // originals; the new plan then applies on top.
    let staged_originals = Checkpoint::staging_contents(&workspace, chat_id);
    let mut restore: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    if let Some(existing) = &existing {
        for file in existing_files(existing) {
            if let Some(content) = staged_originals.get(&file) {
                restore.insert(file, content.clone());
            }
        }
    }
    if apply_files {
        for (file, content) in &plan {
            restore.insert(file.clone(), content.clone());
        }
    }
    // Capture originals before any write (first capture wins).
    let restore_keys: Vec<String> = restore.keys().cloned().collect();
    Checkpoint::staging_capture(&workspace, chat_id, &restore_keys);
    let originals = Checkpoint::staging_contents(&workspace, chat_id);
    for (file, content) in &restore {
        Checkpoint::write_workspace_file(&workspace, file, content.as_deref());
    }
    let paths: Vec<String> = if apply_files {
        plan.keys().cloned().collect()
    } else {
        Vec::new()
    };
    let mut files: Vec<FileDiff> = paths
        .iter()
        .filter_map(|file| {
            file_diff(
                file,
                originals.get(file).and_then(Option::as_deref),
                Checkpoint::read_workspace_file(&workspace, file).as_deref(),
                FULL_CONTEXT,
            )
        })
        .collect();
    apply_patch_budget(&mut files);
    let revert = if apply_files {
        let snapshot_id = existing
            .as_ref()
            .and_then(|revert| {
                revert
                    .get("snapshot")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("staging-{}", chrono::Utc::now().timestamp_millis()));
        json!({
            "messageID": message_id,
            "snapshot": snapshot_id,
            "files": files.iter().map(FileDiff::json).collect::<Vec<_>>(),
        })
    } else {
        // Metadata-only stage: no snapshot is captured or persisted
        // (upstream `revertFiles ? original : undefined` omits the field).
        json!({
            "messageID": message_id,
            "files": Vec::<Value>::new(),
        })
    };
    state
        .store
        .set_revert(chat_id, Some(&revert))
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    state.runs.emit(
        chat_id,
        ServerEvent::new(
            "session.revert.staged",
            json!({"sessionID": chat_id, "revert": revert}),
        ),
    );
    Ok(revert)
}

/// `DELETE /api/session/:id/revert` (upstream `SessionRevert.clear`).
pub async fn clear_revert(state: &ServerState, chat_id: &str) -> Result<(), RevertError> {
    let Some(existing) = state
        .store
        .get_revert(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?
    else {
        return Ok(());
    };
    let workspace = workspace_of_chat(state, chat_id).await;
    let originals = Checkpoint::staging_contents(&workspace, chat_id);
    for file in existing_files(&existing) {
        if let Some(content) = originals.get(&file) {
            Checkpoint::write_workspace_file(&workspace, &file, content.as_deref());
        }
    }
    Checkpoint::staging_clear(&workspace, chat_id);
    state
        .store
        .set_revert(chat_id, None)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    state.runs.emit(
        chat_id,
        ServerEvent::new("session.revert.cleared", json!({"sessionID": chat_id})),
    );
    Ok(())
}

/// Commits a staged revert (upstream projector arm): truncates
/// messages from the boundary, purges queued inbox since, drops
/// the staged state. No-op when nothing is staged.
pub async fn commit_revert(state: &ServerState, chat_id: &str) -> Result<(), RevertError> {
    let Some(existing) = state
        .store
        .get_revert(chat_id)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?
    else {
        return Ok(());
    };
    let boundary = existing["messageID"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let since = state
        .store
        .truncate_messages_from(chat_id, &boundary)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    if let Some(since) = &since {
        let _ = state.store.delete_queued_inbox_since(chat_id, since).await;
        // Release blob refs at/after the boundary (upstream
        // releaseFrom). Staged boundary ids are DB stub ids, so the
        // ordinal resolves by the boundary row's timestamp: first
        // rollout line at/after it.
        if let Some(path) = stark_store::rollout::find_rollout(&state.harness_root, chat_id) {
            let lines = stark_store::rollout::read_rollout(&path);
            if let Some((index, _)) = lines
                .iter()
                .enumerate()
                .find(|(_, line)| line.timestamp.as_str() >= since.as_str())
            {
                let ordinal = lines[index].ordinal.unwrap_or(index as u64 + 1) as i64;
                let _ = state.store.release_blob_refs_from(chat_id, ordinal).await;
            }
        }
    }
    let workspace = workspace_of_chat(state, chat_id).await;
    Checkpoint::staging_clear(&workspace, chat_id);
    state
        .store
        .set_revert(chat_id, None)
        .await
        .map_err(|error| RevertError::Invalid(error.to_string()))?;
    state.runs.emit(
        chat_id,
        ServerEvent::new(
            "session.revert.committed",
            json!({"sessionID": chat_id, "to": boundary}),
        ),
    );
    stark_core::plugins::goal_reconcile(&state.store, chat_id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_diff_shapes() {
        let added = file_diff("a.txt", None, Some(b"one\ntwo\n"), 3).unwrap();
        assert_eq!(added.status, "added");
        assert_eq!(added.additions, 2);
        assert!(added.patch.starts_with(
            "diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n"
        ));
        let modified = file_diff("a.txt", Some(b"one\ntwo\n"), Some(b"one\nTWO\n"), 3).unwrap();
        assert_eq!(modified.status, "modified");
        assert_eq!((modified.additions, modified.deletions), (1, 1));
        let deleted = file_diff("a.txt", Some(b"x\n"), None, 3).unwrap();
        assert_eq!(deleted.status, "deleted");
        assert!(deleted.patch.contains("--- a/a.txt\n+++ /dev/null"));
        assert!(file_diff("a.txt", Some(b"x\n"), Some(b"x\n"), 3).is_none());
        let binary = file_diff("bin", None, Some(b"\x00\x01"), 3).unwrap();
        assert_eq!(binary.patch, "");
        assert_eq!(binary.additions, 0);
    }
}
