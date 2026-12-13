//! Instruction sources, hashing, diffing, and rendering — a port of
//! upstream OpenCode's instruction system:
//!
//! - `vendor/opencode/packages/core/src/instructions/index.ts` (Source,
//!   combine, diff, hash, renderInitial/renderUpdate, listUpdate)
//! - `vendor/opencode/packages/core/src/instruction-discovery.ts`
//!   (`core/instructions`: global + project AGENTS.md/CLAUDE.md discovery)
//! - `vendor/opencode/packages/core/src/instructions/builtins.ts`
//!   (`core/date`, `core/environment`)
//! - `vendor/opencode/packages/core/src/session/cwd-instructions.ts`
//!   (`core/cwd-instructions`)
//! - `vendor/opencode/packages/core/src/session/instructions.ts`
//!   (bounded reads, ancestor walks, MAX_BYTES)
//! - `vendor/opencode/packages/core/src/instructions/agent.ts`
//!   (`core/agent` selected-agent instructions)
//! - `vendor/opencode/packages/core/src/skill/instructions.ts`
//!   (`core/skill-guidance`), `mcp/instructions.ts` (`core/mcp` — key is
//!   `mcp/instructions` upstream; see below), and
//!   `session/instruction-entry.ts` (`api/<key>` entries)
//!
//! Values are canonical JSON. Identical values render identical bytes, so an
//! unchanged source never breaks the cached prompt prefix; changes become
//! chronological update messages (see `InstructionState` in
//! `stark-store::instructions`).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/context.ts):
//! the references source is not assembled here yet — Stark has no
//! reference concept; its slot reads Removed. Machines
//! (`core/machines/v2`) are assembled from the machine registry.
//! Codemode sources (`core/codemode`, `core/codemode-agents`) are
//! assembled by `context.rs` from `codemode_source`/
//! `codemode_agents_source` below.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// One instruction source's observed value.
#[derive(Clone, Debug, PartialEq)]
pub enum Observed {
    Value(Value),
    /// The read failed temporarily; the stored value stands.
    Unavailable,
    /// An observed absence: the source exists but its value is gone.
    Removed,
}

/// key → sha256 hex (or `"removed"` inside a delta).
pub type Values = BTreeMap<String, String>;

/// The result of diffing a fresh observation against the stored fold.
#[derive(Clone, Debug, PartialEq)]
pub struct Admission {
    pub delta: BTreeMap<String, String>,
    pub blobs: BTreeMap<String, Value>,
    pub current: Values,
}

/// One composable instruction source over canonical JSON.
#[allow(clippy::type_complexity)]
pub struct Source {
    pub key: String,
    read: Arc<dyn Fn() -> Observed + Send + Sync>,
    initial: Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>,
    changed: Arc<dyn Fn(&Value, &Value) -> Option<String> + Send + Sync>,
    removed: Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>,
}

impl Source {
    pub fn new(
        key: impl Into<String>,
        read: impl Fn() -> Observed + Send + Sync + 'static,
        initial: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
        changed: impl Fn(&Value, &Value) -> Option<String> + Send + Sync + 'static,
        removed: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            key: key.into(),
            read: Arc::new(read),
            initial: Arc::new(initial),
            changed: Arc::new(changed),
            removed: Arc::new(removed),
        }
    }

    /// A source whose value is already known.
    pub fn value(
        key: impl Into<String>,
        value: Value,
        initial: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
        changed: impl Fn(&Value, &Value) -> Option<String> + Send + Sync + 'static,
        removed: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self::new(
            key,
            move || Observed::Value(value.clone()),
            initial,
            changed,
            removed,
        )
    }

    pub fn read(&self) -> Observed {
        (self.read)()
    }

    fn require_text(&self, kind: &str, text: String) -> String {
        assert!(
            !text.is_empty(),
            "instruction source {} rendered an empty {kind}",
            self.key
        );
        text
    }

    pub fn render_initial(&self, value: &Value) -> Option<String> {
        (self.initial)(value).map(|text| self.require_text("initial", text))
    }

    pub fn render_changed(&self, previous: &Value, current: &Value) -> Option<String> {
        (self.changed)(previous, current).map(|text| self.require_text("changed", text))
    }

    pub fn render_removed(&self, previous: &Value) -> Option<String> {
        (self.removed)(previous).map(|text| self.require_text("removed", text))
    }
}

/// One source's rendered text, keyed so consumers can tell sources apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub key: String,
    pub text: String,
}

/// Ordered sources; duplicate keys are an error, like upstream's
/// `DuplicateKeyError`.
pub fn combine(lists: Vec<Vec<Source>>) -> Result<Vec<Source>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for list in lists {
        for source in list {
            if !seen.insert(source.key.clone()) {
                return Err(format!("Duplicate instruction key: {}", source.key));
            }
            out.push(source);
        }
    }
    Ok(out)
}

pub fn read_all(list: &[Source]) -> Vec<(String, Observed)> {
    list.iter()
        .map(|source| (source.key.clone(), source.read()))
        .collect()
}

/// Canonical JSON: object keys sorted, no whitespace (upstream
/// `util/canonical-json.ts`).
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, entry)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(*key).unwrap_or_default(),
                        canonical_json(entry)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

pub fn hash(value: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical_json(value).as_bytes()))
}

/// Diffs an observation against the previous fold. With no previous fold,
/// any `Unavailable` source blocks initialization.
pub fn diff(
    observed: &[(String, Observed)],
    previous: Option<&Values>,
) -> Result<Admission, Vec<String>> {
    if previous.is_none() {
        let blocked: Vec<String> = observed
            .iter()
            .filter(|(_, value)| *value == Observed::Unavailable)
            .map(|(key, _)| key.clone())
            .collect();
        if !blocked.is_empty() {
            return Err(blocked);
        }
    }
    let mut delta: BTreeMap<String, String> = BTreeMap::new();
    let mut blobs: BTreeMap<String, Value> = BTreeMap::new();
    for (key, value) in observed {
        match value {
            Observed::Unavailable => continue,
            Observed::Removed => {
                if previous.is_some_and(|previous| previous.contains_key(key)) {
                    delta.insert(key.clone(), "removed".to_string());
                }
            }
            Observed::Value(value) => {
                let next = hash(value);
                if previous.is_some_and(|previous| previous.get(key) == Some(&next)) {
                    continue;
                }
                delta.insert(key.clone(), next.clone());
                blobs.insert(next, value.clone());
            }
        }
    }
    let mut current = previous.cloned().unwrap_or_default();
    stark_store::apply_hash_delta(&mut current, &delta);
    Ok(Admission {
        delta,
        blobs,
        current,
    })
}

pub fn render_initial(list: &[Source], values: &BTreeMap<String, Value>) -> Vec<Rendered> {
    let mut out = Vec::new();
    for source in list {
        let Some(value) = values.get(&source.key) else {
            continue;
        };
        if let Some(text) = source.render_initial(value) {
            out.push(Rendered {
                key: source.key.clone(),
                text,
            });
        }
    }
    out
}

/// The text models see for rendered sources.
pub fn join(rendered: &[Rendered]) -> String {
    rendered
        .iter()
        .map(|part| part.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn render_update(
    list: &[Source],
    previous: &BTreeMap<String, Value>,
    delta: &BTreeMap<String, Option<Value>>,
) -> String {
    let mut parts = Vec::new();
    for source in list {
        let Some(current) = delta.get(&source.key) else {
            continue;
        };
        match current {
            None => {
                let Some(previous_value) = previous.get(&source.key) else {
                    continue;
                };
                if let Some(text) = source.render_removed(previous_value) {
                    parts.push(text);
                }
            }
            Some(next) => {
                let text = match previous.get(&source.key) {
                    Some(previous_value) => source.render_changed(previous_value, next),
                    None => source.render_initial(next),
                };
                if let Some(text) = text {
                    parts.push(text);
                }
            }
        }
    }
    parts.join("\n\n")
}

/// Keyed-list diff used by list-style sources (skills, discovery, MCP).
pub struct KeyDiff<T> {
    pub added: Vec<T>,
    pub removed: Vec<T>,
    pub changed: Vec<(T, T)>,
}

pub fn diff_by_key<T: Clone>(
    previous: &[T],
    current: &[T],
    key: impl Fn(&T) -> String,
    changed: impl Fn(&T, &T) -> bool,
) -> KeyDiff<T> {
    let previous_keys: HashSet<String> = previous.iter().map(&key).collect();
    let current_keys: HashSet<String> = current.iter().map(&key).collect();
    let previous_by_key: BTreeMap<String, T> = previous
        .iter()
        .map(|item| (key(item), item.clone()))
        .collect();
    let added = current
        .iter()
        .filter(|item| !previous_keys.contains(&key(item)))
        .cloned()
        .collect();
    let removed = previous
        .iter()
        .filter(|item| !current_keys.contains(&key(item)))
        .cloned()
        .collect();
    let changed = current
        .iter()
        .filter_map(|item| {
            let before = previous_by_key.get(&key(item))?;
            changed(before, item).then(|| (before.clone(), item.clone()))
        })
        .collect();
    KeyDiff {
        added,
        removed,
        changed,
    }
}

/// Renders a keyed list update: added/changed/removed deltas, or the full
/// list restated when nothing differs (upstream `Instructions.listUpdate`).
#[allow(clippy::too_many_arguments)]
pub fn list_update<T: Clone>(
    previous: &[T],
    current: &[T],
    key: impl Fn(&T) -> String,
    changed: impl Fn(&T, &T) -> bool,
    entries: impl Fn(&[T]) -> Vec<String>,
    render: impl Fn(&[T]) -> String,
    replaced: &str,
    added_text: &str,
    changed_text: &str,
    removed_text: impl Fn(&[String]) -> String,
) -> String {
    let diff = diff_by_key(previous, current, &key, &changed);
    if diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty() {
        return [replaced.to_string(), render(current)].join("\n");
    }
    let mut parts: Vec<String> = Vec::new();
    if !diff.added.is_empty() {
        parts.push(added_text.to_string());
        parts.extend(entries(&diff.added));
    }
    if !diff.changed.is_empty() {
        parts.push(changed_text.to_string());
        let current_changed: Vec<T> = diff.changed.iter().map(|(_, next)| next.clone()).collect();
        parts.extend(entries(&current_changed));
    }
    if !diff.removed.is_empty() {
        let keys: Vec<String> = diff.removed.iter().map(&key).collect();
        parts.push(removed_text(&keys));
    }
    parts.join("\n")
}

// ---------------------------------------------------------------------------
// Bounded file reads and ancestor discovery (session/instructions.ts)

/// Guidance larger than this is skipped instead of crowding out history.
pub const MAX_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryFile {
    pub path: String,
    pub content: String,
}

impl DiscoveryFile {
    pub fn to_value(&self) -> Value {
        serde_json::json!({ "path": self.path, "content": self.content })
    }
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            path: value.get("path")?.as_str()?.to_string(),
            content: value.get("content")?.as_str()?.to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    File(DiscoveryFile),
    Unavailable,
}

/// One bounded read: follows symlinks, rejects oversized targets before
/// decoding. Access-denied reads as absent; other failures as unavailable.
pub fn read_file(target: &Path, display_path: &str) -> Option<ReadOutcome> {
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) => {
            return match error.kind() {
                std::io::ErrorKind::PermissionDenied => None,
                std::io::ErrorKind::NotFound => None,
                _ => Some(ReadOutcome::Unavailable),
            };
        }
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return None;
    }
    match std::fs::read(target) {
        Ok(bytes) => {
            if bytes.len() > MAX_BYTES {
                return None;
            }
            Some(ReadOutcome::File(DiscoveryFile {
                path: display_path.to_string(),
                content: String::from_utf8_lossy(&bytes).to_string(),
            }))
        }
        Err(error) => match error.kind() {
            std::io::ErrorKind::PermissionDenied => None,
            _ => Some(ReadOutcome::Unavailable),
        },
    }
}

/// Reads candidate paths in priority order; first found file wins.
pub fn read_first(
    targets: &[PathBuf],
    format_path: impl Fn(&Path) -> String,
) -> Option<ReadOutcome> {
    let mut unavailable = false;
    for target in targets {
        match read_file(target, &format_path(target)) {
            Some(ReadOutcome::File(file)) => return Some(ReadOutcome::File(file)),
            Some(ReadOutcome::Unavailable) => unavailable = true,
            None => {}
        }
    }
    unavailable.then_some(ReadOutcome::Unavailable)
}

/// Walks upward from `start`, stopping inclusively at `stop` (or the
/// filesystem root), picking the highest-priority instruction file per
/// directory. Directory order is nearest-first.
pub fn discover_up(
    start: &Path,
    stop: Option<&Path>,
    names: &[&str],
    exclude: Option<&HashSet<PathBuf>>,
) -> (Vec<DiscoveryFile>, bool) {
    let mut files = Vec::new();
    let mut unavailable = false;
    for dir in ancestors(start, stop) {
        let targets: Vec<PathBuf> = names
            .iter()
            .map(|name| dir.join(name))
            .filter(|target| exclude.is_none_or(|excluded| !excluded.contains(target)))
            .collect();
        match read_first(&targets, |path| path.to_string_lossy().to_string()) {
            Some(ReadOutcome::File(file)) => files.push(file),
            Some(ReadOutcome::Unavailable) => unavailable = true,
            None => {}
        }
    }
    (files, unavailable)
}

pub fn ancestors(start: &Path, stop: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = start.to_path_buf();
    loop {
        dirs.push(current.clone());
        if stop.is_some_and(|stop| same_directory(&current, stop)) {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    dirs
}

pub fn same_directory(left: &Path, right: &Path) -> bool {
    left == right || {
        #[cfg(windows)]
        {
            left.to_string_lossy()
                .eq_ignore_ascii_case(right.to_string_lossy().as_ref())
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

pub fn contains_directory(parent: &Path, child: &Path) -> bool {
    child == parent || child.starts_with(parent)
}

/// Instruction filenames in priority order: CLAUDE.md stands in for
/// AGENTS.md in a directory that has none.
pub fn filenames(claude: bool) -> Vec<&'static str> {
    if claude {
        vec!["AGENTS.md", "CLAUDE.md"]
    } else {
        vec!["AGENTS.md"]
    }
}

/// The project root: the nearest ancestor carrying `.git`, else the
/// workspace itself (upstream `location.project.directory`).
pub fn project_root(workspace: &Path) -> PathBuf {
    let mut current = workspace.to_path_buf();
    loop {
        if current.join(".git").exists() {
            return current;
        }
        let Some(parent) = current.parent() else {
            return workspace.to_path_buf();
        };
        if parent == current {
            return workspace.to_path_buf();
        }
        current = parent.to_path_buf();
    }
}

// ---------------------------------------------------------------------------
// Discovery source (core/instructions)

pub fn render_discovery(files: &[DiscoveryFile]) -> String {
    files
        .iter()
        .map(|file| format!("Instructions from: {}\n{}", file.path, file.content))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn discovery_files_from(value: &Value) -> Vec<DiscoveryFile> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(DiscoveryFile::from_value).collect())
        .unwrap_or_default()
}

fn discovery_render_update(previous: &Value, current: &Value) -> Option<String> {
    let previous = discovery_files_from(previous);
    let current = discovery_files_from(current);
    let diff = diff_by_key(
        &previous,
        &current,
        |file| file.path.clone(),
        |before, after| before.content != after.content,
    );
    let mut parts: Vec<String> = Vec::new();
    for file in &diff.removed {
        parts.push(format!(
            "The instructions from {} no longer apply.",
            file.path
        ));
    }
    for file in &diff.added {
        parts.push(format!(
            "New instructions apply from:\n{}",
            render_discovery(std::slice::from_ref(file))
        ));
    }
    for (before, after) in &diff.changed {
        let replacement = format!(
            "The instructions changed:\n{}",
            render_discovery(std::slice::from_ref(after))
        );
        let patch = unified_diff(&before.content, &after.content, &after.path);
        let diff_text = format!(
            "The instructions from {} changed. Here's the diff:\n```diff\n{}\n```",
            after.path, patch
        );
        parts.push(if diff_text.len() < replacement.len() {
            diff_text
        } else {
            replacement
        });
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// Minimal unified diff (context 3) matching the `diff` package's
/// `createPatch` hunks. Falls back to an empty string for very large inputs,
/// where the caller picks the full-replacement rendering anyway.
pub fn unified_diff(before: &str, after: &str, _path: &str) -> String {
    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();
    const MAX_LINES: usize = 2_000;
    if before_lines.len() > MAX_LINES || after_lines.len() > MAX_LINES {
        return String::new();
    }
    // LCS table over lines.
    let (n, m) = (before_lines.len(), after_lines.len());
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if before_lines[i] == after_lines[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Op {
        Equal(usize, usize),
        Delete(usize),
        Insert(usize),
    }
    let mut ops: Vec<Op> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if before_lines[i] == after_lines[j] {
            ops.push(Op::Equal(i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            ops.push(Op::Delete(i));
            i += 1;
        } else {
            ops.push(Op::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(Op::Insert(j));
        j += 1;
    }
    // Group into hunks with 3 lines of context.
    const CONTEXT: usize = 3;
    let mut hunks: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < ops.len() {
        // Find next change.
        let Some(first) = ops[start..]
            .iter()
            .position(|op| !matches!(op, Op::Equal(..)))
        else {
            break;
        };
        let hunk_start = (start + first).saturating_sub(CONTEXT);
        let mut hunk_end = start + first;
        let mut last_change = hunk_end;
        while hunk_end < ops.len() {
            match ops[hunk_end] {
                Op::Equal(..) => {
                    if hunk_end - last_change > CONTEXT * 2 {
                        break;
                    }
                }
                _ => last_change = hunk_end,
            }
            hunk_end += 1;
        }
        let hunk_end = (last_change + CONTEXT + 1).min(ops.len());
        let slice = &ops[hunk_start..hunk_end];
        let before_start = slice
            .iter()
            .find_map(|op| match op {
                Op::Equal(i, _) | Op::Delete(i) => Some(*i + 1),
                Op::Insert(_) => None,
            })
            .unwrap_or(1);
        let after_start = slice
            .iter()
            .find_map(|op| match op {
                Op::Equal(_, j) | Op::Insert(j) => Some(*j + 1),
                Op::Delete(_) => None,
            })
            .unwrap_or(1);
        let before_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Delete(_)))
            .count();
        let after_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Insert(_)))
            .count();
        let mut hunk = format!("@@ -{before_start},{before_count} +{after_start},{after_count} @@");
        for op in slice {
            match op {
                Op::Equal(i, _) => hunk.push_str(&format!("\n {}", before_lines[*i])),
                Op::Delete(i) => hunk.push_str(&format!("\n-{}", before_lines[*i])),
                Op::Insert(j) => hunk.push_str(&format!("\n+{}", after_lines[*j])),
            }
        }
        hunks.push(hunk);
        start = hunk_end;
    }
    hunks.join("\n")
}

fn is_instruction_url(source: &str) -> bool {
    reqwest::Url::parse(source).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn globset_for(pattern: &str) -> Option<globset::GlobSet> {
    let glob = globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .ok()?;
    globset::GlobSetBuilder::new().add(glob).build().ok()
}

fn glob_walk(
    dir: &Path,
    set: &globset::GlobSet,
    base: &Path,
    absolute: bool,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            glob_walk(&path, set, base, absolute, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let candidate = if absolute {
            path.clone()
        } else {
            path.strip_prefix(base).unwrap_or(&path).to_path_buf()
        };
        // Depth-accurate like upstream `glob` scans (`*` never crosses
        // `/` with literal_separator): no bare-filename fallback, so
        // `*.md` cannot match `docs/a.md` from the base directory.
        if set.is_match(&candidate) {
            out.push(path);
        }
    }
}

fn glob_in_dir(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let Some(set) = globset_for(pattern) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    glob_walk(dir, &set, dir, false, &mut out);
    out.sort();
    out.dedup();
    out
}

fn glob_up_pattern(pattern: &str, start: &Path, stop: &Path) -> Vec<PathBuf> {
    let Some(set) = globset_for(pattern) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in ancestors(start, Some(stop)) {
        let mut found = Vec::new();
        glob_walk(&dir, &set, &dir, false, &mut found);
        found.sort();
        out.extend(found);
    }
    out
}

fn glob_absolute(pattern: &str) -> Vec<PathBuf> {
    let path = Path::new(pattern);
    if let Some(parent) = path.parent()
        && parent.is_dir()
        && let Some(name) = path.file_name().and_then(|name| name.to_str())
    {
        // Literal parent: match the basename pattern in it, recursively
        // (upstream scans with the basename as the pattern).
        let mut found = glob_in_dir(parent, name);
        found.retain(|candidate| candidate.is_file());
        return found;
    }
    // Whole-pattern glob from the literal prefix directory.
    let mut prefix = PathBuf::new();
    for component in path.components() {
        let text = component.as_os_str().to_string_lossy();
        if text.contains(['*', '?', '[']) {
            break;
        }
        prefix.push(component.as_os_str());
    }
    if prefix.as_os_str().is_empty() || !prefix.is_dir() {
        return Vec::new();
    }
    let Some(set) = globset_for(pattern) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    glob_walk(&prefix, &set, &prefix, true, &mut out);
    out.sort();
    out.dedup();
    out
}

static REMOTE_INSTRUCTIONS: OnceLock<Mutex<(String, HashMap<String, String>)>> = OnceLock::new();

/// Remote instruction contents keyed by URL (upstream `configured.remote`):
/// fetched when the config signature changes, last good copy kept on
/// failure. Fetches run on a side thread (reqwest blocking cannot start
/// inside the async prepare) with a bounded wait.
fn remote_instruction_files(urls: &[String], signature: &str) -> HashMap<String, String> {
    let cell = REMOTE_INSTRUCTIONS.get_or_init(|| Mutex::new((String::new(), HashMap::new())));
    {
        let guard = cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.0 == signature {
            return urls
                .iter()
                .filter_map(|url| {
                    guard
                        .1
                        .get(url)
                        .map(|content| (url.clone(), content.clone()))
                })
                .collect();
        }
    }
    let wanted: Vec<String> = urls.to_vec();
    let (tx, rx) = std::sync::mpsc::channel::<HashMap<String, String>>();
    std::thread::spawn(move || {
        let mut fetched = HashMap::new();
        if let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
        {
            for url in &wanted {
                if let Ok(response) = client.get(url).send()
                    && response.status().is_success()
                    && let Ok(bytes) = response.bytes()
                {
                    fetched.insert(url.clone(), String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
        let _ = tx.send(fetched);
    });
    let wait = std::time::Duration::from_secs(5 * urls.len() as u64 + 5);
    let fetched = rx.recv_timeout(wait).unwrap_or_default();
    let mut guard = cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.0 == signature {
        // Another selection refreshed first; keep the fresher cache.
        return urls
            .iter()
            .filter_map(|url| {
                guard
                    .1
                    .get(url)
                    .map(|content| (url.clone(), content.clone()))
            })
            .collect();
    }
    for (url, content) in fetched {
        guard.1.insert(url, content);
    }
    guard.0 = signature.to_string();
    urls.iter()
        .filter_map(|url| {
            guard
                .1
                .get(url)
                .map(|content| (url.clone(), content.clone()))
        })
        .collect()
}

/// Files from the documents' `instructions` arrays: union in document
/// order, globs resolved upward from the workspace (or absolute),
/// sorted per source, later duplicates by resolved path dropped.
fn configured_instruction_files(
    docs: &[stark_config::document::ConfigEntry],
    workspace: &Path,
    project_root: &Path,
) -> (Vec<DiscoveryFile>, bool) {
    let mut sources: Vec<String> = Vec::new();
    for entry in docs {
        if let Some(Value::Array(items)) = entry.value.get("instructions") {
            for item in items.iter().filter_map(Value::as_str) {
                if !sources.iter().any(|seen| seen == item) {
                    sources.push(item.to_string());
                }
            }
        }
    }
    if sources.is_empty() {
        return (Vec::new(), false);
    }
    let urls: Vec<String> = sources
        .iter()
        .filter(|source| is_instruction_url(source))
        .cloned()
        .collect();
    let remote = if urls.is_empty() {
        HashMap::new()
    } else {
        let signature_value = Value::Array(
            docs.iter()
                .map(|entry| {
                    serde_json::json!({
                        "source": entry.source,
                        "instructions": entry.value.get("instructions").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect(),
        );
        let signature_text = serde_json::to_string(&signature_value).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(signature_text.as_bytes());
        let signature: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        remote_instruction_files(&urls, &signature)
    };

    let mut files: Vec<DiscoveryFile> = Vec::new();
    let mut unavailable = false;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for source in &sources {
        if is_instruction_url(source) {
            if let Some(content) = remote.get(source) {
                files.push(DiscoveryFile {
                    path: source.clone(),
                    content: content.clone(),
                });
            }
            continue;
        }
        let expanded = match source.strip_prefix("~/") {
            Some(rest) => home_dir()
                .map(|home| home.join(rest).to_string_lossy().into_owned())
                .unwrap_or_else(|| source.clone()),
            None => source.clone(),
        };
        let matched = if Path::new(&expanded).is_absolute() {
            glob_absolute(&expanded)
        } else {
            glob_up_pattern(&expanded, workspace, project_root)
        };
        for path in matched {
            if !seen.insert(path.clone()) {
                continue;
            }
            match read_file(&path, &path.to_string_lossy()) {
                Some(ReadOutcome::File(file)) => files.push(file),
                Some(ReadOutcome::Unavailable) => unavailable = true,
                None => {}
            }
        }
    }
    (files, unavailable)
}

/// The discovery source value: global files first, then project files
/// nearest-first, then configured files from the layered config
/// documents' `instructions` arrays (glob patterns resolved upward
/// from the workspace, absolute globs, `~/` expansion, and http(s) URLs
/// fetched on config-signature change with last-good retention —
/// upstream `config/plugin/instruction.ts`).
///
/// DIVERGES FROM vendor/opencode
/// (packages/core/src/config/plugin/instruction.ts): no file watcher —
/// files are re-read on each selection, which is behaviorally
/// equivalent for a single-user local harness (edits land on the next
/// step instead of pushing a reload). The global file is the harness
/// `.deep_agents` dir instead of the user config dir.
pub fn discovery_source(harness_root: &Path, workspace: &Path, claude: bool) -> Vec<Source> {
    let harness_root = harness_root.to_path_buf();
    let workspace = workspace.to_path_buf();
    vec![Source::new(
        "core/instructions",
        move || {
            let names = filenames(claude);
            let mut files: Vec<DiscoveryFile> = Vec::new();
            let mut unavailable = false;
            // Global: harness AGENTS.md, else ~/.claude/CLAUDE.md.
            let global_targets = discovery_global_targets(&harness_root, claude);
            match read_first(&global_targets, |path| path.to_string_lossy().to_string()) {
                Some(ReadOutcome::File(file)) => files.push(file),
                Some(ReadOutcome::Unavailable) => unavailable = true,
                None => {}
            }
            // Project: walk from the workspace up to the stop (home when the
            // workspace is under it, else the project root), inclusive.
            let root = project_root(&workspace);
            let home = home_dir();
            let stop = match &home {
                Some(home) if contains_directory(home, &workspace) => home.clone(),
                _ => root.clone(),
            };
            let (mut project_files, project_unavailable) =
                discover_up(&workspace, Some(&stop), &names.to_vec(), None);
            unavailable |= project_unavailable;
            files.append(&mut project_files);
            // Configured `instructions` sources (glob/URL) from every
            // layered config document, in document order.
            let docs = stark_config::document::load_documents(&harness_root, Some(&workspace));
            let (mut configured, configured_unavailable) =
                configured_instruction_files(&docs, &workspace, &root);
            unavailable |= configured_unavailable;
            files.append(&mut configured);
            // Console instruction files (upstream discovery editor
            // adds them after configured sources).
            for item in crate::console::current_instruction_files() {
                files.push(DiscoveryFile {
                    path: format!("OpenCode Console instruction {}", item.0),
                    content: item.1,
                });
            }
            // Upstream editors key files by path: a later add for the
            // same path replaces the value in place.
            let mut deduped: Vec<DiscoveryFile> = Vec::new();
            for file in files {
                if let Some(existing) = deduped.iter_mut().find(|seen| seen.path == file.path) {
                    existing.content = file.content;
                } else {
                    deduped.push(file);
                }
            }
            let files = deduped;
            if unavailable {
                Observed::Unavailable
            } else if files.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(
                    files.iter().map(DiscoveryFile::to_value).collect(),
                ))
            }
        },
        |value| Some(render_discovery(&discovery_files_from(value))),
        discovery_render_update,
        |_| Some("Previously loaded instructions no longer apply.".to_string()),
    )]
}

fn discovery_global_targets(harness_root: &Path, claude: bool) -> Vec<PathBuf> {
    let mut targets = vec![harness_root.join(".deep_agents").join("AGENTS.md")];
    if claude && let Some(home) = home_dir() {
        targets.push(home.join(".claude").join("CLAUDE.md"));
    }
    targets
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

// ---------------------------------------------------------------------------
// Built-ins (core/date, core/environment)

pub fn date_source() -> Vec<Source> {
    vec![Source::new(
        "core/date",
        || Observed::Value(Value::String(js_date_string(chrono::Local::now()))),
        |value| value.as_str().map(|date| format!("Today's date: {date}")),
        |_, value| {
            value
                .as_str()
                .map(|date| format!("Today's date is now: {date}"))
        },
        |_| None,
    )]
}

/// JS `Date.toDateString()`: `Thu Dec 10 2026`.
pub fn js_date_string(date: chrono::DateTime<chrono::Local>) -> String {
    date.format("%a %b %d %Y").to_string()
}

pub fn platform_label() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// The environment block (upstream `builtins.ts` `environment()`), local
/// case: a cwd on this server. `cwd` is the session working directory when
/// one is set and differs from the location directory.
pub fn environment_block(
    cwd: Option<&Path>,
    directory: &Path,
    project_directory: &Path,
    git: bool,
    platform: &str,
    temporary: &Path,
) -> String {
    let prefer = format!(
        "  Prefer {} over generic system temporary directories such as /tmp; it is pre-created and approved for external access.",
        temporary.display()
    );
    let lines: Vec<String> = match cwd {
        None => vec![
            format!("  Working directory: {}", directory.display()),
            format!("  Workspace root folder: {}", project_directory.display()),
            format!(
                "  Is directory a git repo: {}",
                if git { "yes" } else { "no" }
            ),
            format!("  Platform: {platform}"),
            prefer,
        ],
        Some(cwd) if cwd == directory => vec![
            format!("  Working directory: {}", directory.display()),
            format!("  Workspace root folder: {}", project_directory.display()),
            format!(
                "  Is directory a git repo: {}",
                if git { "yes" } else { "no" }
            ),
            format!("  Platform: {platform}"),
            prefer,
        ],
        Some(cwd) => vec![
            format!("  Working directory: {}", cwd.display()),
            format!("  Platform: {platform}"),
            prefer,
        ],
    };
    format!("<env>\n{}\n</env>", lines.join("\n"))
}

pub fn builtins_source(harness_root: &Path, workspace: &Path, cwd: Option<&Path>) -> Vec<Source> {
    let directory = workspace.to_path_buf();
    let project_directory = project_root(workspace);
    let git = project_directory.join(".git").exists();
    let cwd = cwd.map(Path::to_path_buf);
    let temporary = harness_root.join(".deep_agents").join("tmp");
    let _ = std::fs::create_dir_all(&temporary);
    let mut out = date_source();
    out.push(Source::new(
        "core/environment",
        move || {
            Observed::Value(Value::String(environment_block(
                cwd.as_deref(),
                &directory,
                &project_directory,
                git,
                platform_label(),
                &temporary,
            )))
        },
        |value| {
            value
                .as_str()
                .map(|env| format!("Here is some useful information about the environment you are running in:\n{env}"))
        },
        |_, value| {
            value
                .as_str()
                .map(|env| format!("The environment you are running in is now:\n{env}"))
        },
        |_| None,
    ));
    out
}

// ---------------------------------------------------------------------------
// Cwd instructions (core/cwd-instructions)

/// Loads the working directory's own instruction file(s). On a local Stark
/// session the cwd is the location directory, which discovery already
/// covers, so this normally reads `Removed` — exactly upstream's
/// `coveredByDiscovery` short-circuit.
pub fn cwd_instructions_source(
    workspace: &Path,
    cwd: Option<&Path>,
    has_stored: bool,
    claude: bool,
) -> Vec<Source> {
    let workspace = workspace.to_path_buf();
    let cwd = cwd.map(Path::to_path_buf);
    vec![Source::new(
        "core/cwd-instructions",
        move || {
            let effective = cwd.clone().unwrap_or_else(|| workspace.clone());
            // coveredByDiscovery: cwd is the location directory, or the
            // location sits inside the cwd inside the project.
            let project = project_root(&workspace);
            let covered = effective == workspace
                || (contains_directory(&project, &effective)
                    && contains_directory(&effective, &workspace));
            if covered {
                return Observed::Removed;
            }
            let names = filenames(claude);
            let (files, unavailable) = discover_up(&effective, Some(&project), &names, None);
            if unavailable && has_stored {
                return Observed::Unavailable;
            }
            if files.is_empty() {
                Observed::Removed
            } else if files.len() == 1 {
                Observed::Value(files[0].to_value())
            } else {
                Observed::Value(Value::Array(
                    files.iter().map(DiscoveryFile::to_value).collect(),
                ))
            }
        },
        |value| {
            let files = cwd_files_from(value);
            (!files.is_empty()).then(|| render_discovery(&files))
        },
        |_, value| {
            let files = cwd_files_from(value);
            (!files.is_empty()).then(|| render_discovery(&files))
        },
        |_| Some("The previous working directory instructions no longer apply.".to_string()),
    )]
}

fn cwd_files_from(value: &Value) -> Vec<DiscoveryFile> {
    if value.is_array() {
        discovery_files_from(value)
    } else {
        DiscoveryFile::from_value(value).into_iter().collect()
    }
}

// ---------------------------------------------------------------------------
// Agent instructions (core/agent)

/// The selected-agent instructions value (upstream
/// `instructions/agent.ts` `selected`): both texts are stored with the
/// value so the unselected text can still be sent after a switch.
pub fn agent_source(agent_id: &str, agent_name: &str, instructions: Option<&str>) -> Vec<Source> {
    let Some(instructions) = instructions.map(str::trim).filter(|text| !text.is_empty()) else {
        return vec![Source::new(
            "core/agent",
            || Observed::Removed,
            |_| None,
            |_, _| None,
            |_| None,
        )];
    };
    let instructions = instructions.to_string();
    let id = agent_id.to_string();
    let name = agent_name.to_string();
    vec![Source::new(
        "core/agent",
        move || {
            Observed::Value(serde_json::json!({
                "id": id,
                "active": format!("You are the {name} agent. Follow these instructions while you are the {name} agent:\n\n{instructions}"),
                "inactive": format!("You are no longer the {name} agent. Stop following the instructions you were given as the {name} agent. Keep following anything the user asked for."),
                "changed": format!("Your instructions as the {name} agent changed. These replace the previous ones:\n\n{instructions}"),
            }))
        },
        |value| {
            value
                .get("active")
                .and_then(Value::as_str)
                .map(str::to_string)
        },
        |previous, current| {
            let previous_id = previous.get("id").and_then(Value::as_str).unwrap_or("");
            let current_id = current.get("id").and_then(Value::as_str).unwrap_or("");
            let inactive = previous
                .get("inactive")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let active = current
                .get("active")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let changed = current
                .get("changed")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if previous_id != current_id {
                Some(format!("{inactive}\n\n{active}"))
            } else if previous.get("active") == current.get("active") {
                None
            } else {
                Some(changed.to_string())
            }
        },
        |previous| {
            previous
                .get("inactive")
                .and_then(Value::as_str)
                .map(str::to_string)
        },
    )]
}

// ---------------------------------------------------------------------------
// Skill guidance (core/skill-guidance)

#[derive(Clone, Debug, PartialEq, Eq)]
struct SkillSummaryValue {
    id: String,
    name: String,
    description: String,
}

fn skill_entries(skills: &[SkillSummaryValue]) -> Vec<String> {
    skills
        .iter()
        .flat_map(|skill| {
            [
                "  <skill>".to_string(),
                format!("    <id>{}</id>", skill.id),
                format!("    <name>{}</name>", skill.name),
                format!("    <description>{}</description>", skill.description),
                "  </skill>".to_string(),
            ]
        })
        .collect()
}

fn skill_render(skills: &[SkillSummaryValue]) -> String {
    let mut lines = vec![
        "Skills provide specialized instructions and workflows for specific tasks.".to_string(),
        "Use the skill tool to load a skill when a task matches its description.".to_string(),
        "The user may also invoke a skill directly. When that happens, its instructions appear in the conversation as a <skill_content> block, the same shape the skill tool returns. A skill that is already present this way does not need to be invoked again.".to_string(),
    ];
    if skills.is_empty() {
        lines.push("No skills are currently available.".to_string());
    } else {
        lines.push("<available_skills>".to_string());
        lines.extend(skill_entries(skills));
        lines.push("</available_skills>".to_string());
    }
    lines.join("\n")
}

fn skill_values(value: &Value) -> Vec<SkillSummaryValue> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(SkillSummaryValue {
                        id: item.get("id")?.as_str()?.to_string(),
                        name: item.get("name")?.as_str()?.to_string(),
                        description: item.get("description")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `summaries` are `(id, name, description)` triples, already policy
/// filtered and sorted by id (upstream sorts with `localeCompare`).
pub fn skill_guidance_source(summaries: Vec<(String, String, String)>) -> Vec<Source> {
    let values: Vec<Value> = summaries
        .iter()
        .map(|(id, name, description)| serde_json::json!({ "id": id, "name": name, "description": description }))
        .collect();
    vec![Source::new(
        "core/skill-guidance",
        move || {
            if values.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(values.clone()))
            }
        },
        |value| Some(skill_render(&skill_values(value))),
        |previous, current| {
            let previous = skill_values(previous);
            let current = skill_values(current);
            Some(list_update(
                &previous,
                &current,
                |skill| skill.id.clone(),
                |before, after| {
                    before.name != after.name || before.description != after.description
                },
                skill_entries,
                skill_render,
                "The available skills have changed. This list supersedes the previous available skills list.",
                "New skills are available in addition to those previously listed:",
                "The following skills have changed. Each entry replaces the previously listed skill with the same ID:",
                |ids| {
                    format!(
                        "The following skill IDs are no longer available and must not be used: {}.",
                        ids.join(", ")
                    )
                },
            ))
        },
        |_| {
            Some(
                "Skill guidance is no longer available. Do not use any previously listed skill."
                    .to_string(),
            )
        },
    )]
}

// ---------------------------------------------------------------------------
// MCP instructions (core/mcp-instructions upstream key is `core/mcp`;
// verify: vendor/opencode/packages/core/src/mcp/instructions.ts)

#[derive(Clone, Debug, PartialEq, Eq)]
struct McpSummaryValue {
    server: String,
    instructions: String,
    codemode: bool,
}

fn mcp_entries(servers: &[McpSummaryValue]) -> Vec<String> {
    let mut out = Vec::new();
    for server in servers {
        out.push(format!("  <server name=\"{}\">", server.server));
        if server.codemode {
            out.push(format!(
                "    Use tools from this server through `execute` under `tools[{}]`.",
                serde_json::to_string(&mcp_namespace(&server.server)).unwrap_or_default()
            ));
        }
        for line in server.instructions.split('\n') {
            out.push(format!("    {line}"));
        }
        out.push("  </server>".to_string());
    }
    out
}

/// Upstream `McpTool.namespace(server)` = `normalizedName({name: server})`:
/// every character outside `[a-zA-Z0-9_-]` becomes `_`, case preserved.
pub fn mcp_namespace(server: &str) -> String {
    server
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn mcp_render(servers: &[McpSummaryValue]) -> String {
    let mut lines = vec!["<mcp_instructions>".to_string()];
    lines.extend(mcp_entries(servers));
    lines.push("</mcp_instructions>".to_string());
    lines.join("\n")
}

fn mcp_values(value: &Value) -> Vec<McpSummaryValue> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(McpSummaryValue {
                        server: item.get("server")?.as_str()?.to_string(),
                        instructions: item.get("instructions")?.as_str()?.to_string(),
                        codemode: item
                            .get("codemode")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `summaries` are `(server, instructions, codemode)` triples.
pub fn mcp_instructions_source(summaries: Vec<(String, String, bool)>) -> Vec<Source> {
    let values: Vec<Value> = summaries
        .iter()
        .map(|(server, instructions, codemode)| {
            if *codemode {
                serde_json::json!({ "server": server, "instructions": instructions })
            } else {
                serde_json::json!({ "server": server, "instructions": instructions, "codemode": false })
            }
        })
        .collect();
    vec![Source::new(
        "core/mcp-guidance",
        move || {
            if values.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(values.clone()))
            }
        },
        |value| Some(mcp_render(&mcp_values(value))),
        |previous, current| {
            let previous = mcp_values(previous);
            let current = mcp_values(current);
            Some(list_update(
                &previous,
                &current,
                |server| server.server.clone(),
                |before, after| {
                    before.instructions != after.instructions || before.codemode != after.codemode
                },
                mcp_entries,
                mcp_render,
                "The available MCP server instructions have changed. This list supersedes the previous one.",
                "New MCP server instructions are available in addition to those previously listed:",
                "The following MCP server instructions have changed. Each entry replaces the previously listed server with the same name:",
                |servers| {
                    format!(
                        "Instructions for the following MCP servers are no longer available: {}.",
                        servers.join(", ")
                    )
                },
            ))
        },
        |_| Some("MCP server instructions are no longer available.".to_string()),
    )]
}

// ---------------------------------------------------------------------------
// API instruction entries (api/<key>)

fn render_entry_block(key: &str, value: &Value) -> String {
    let rendered = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    format!("<context key=\"{key}\">\n{rendered}\n</context>")
}

/// One source per stored entry, keyed `api/<key>` (upstream
/// `instruction-entry.ts` `source`), including removed entries so their
/// removal renders the disregard narration.
pub fn entry_source(key: &str, value: Option<Value>, removed: bool) -> Vec<Source> {
    let key = key.to_string();
    vec![Source::new(
        format!("api/{key}"),
        move || {
            if removed {
                Observed::Removed
            } else {
                Observed::Value(value.clone().unwrap_or(Value::Null))
            }
        },
        {
            let key = key.clone();
            move |value| Some(render_entry_block(&key, value))
        },
        {
            let key = key.clone();
            move |_, value| {
                Some(format!(
                    "The context under \"{key}\" changed and supersedes the previous value:\n{}",
                    render_entry_block(&key, value)
                ))
            }
        },
        {
            let key = key.clone();
            move |_| {
                Some(format!(
                    "The context under \"{key}\" no longer applies. Disregard it."
                ))
            }
        },
    )]
}

// ---------------------------------------------------------------------------
// Code Mode sources (core/codemode, core/codemode-agents)

fn codemode_summary_from(value: &Value) -> Option<stark_tools::CodeModeSummary> {
    serde_json::from_value(value.clone()).ok()
}

/// `core/codemode`: the catalog summary as a normal instruction source
/// (upstream `CodeModeInstructions.make`). `None` inventory is upstream's
/// `removed` observation (execute unavailable for this session).
pub fn codemode_source(inventory: Option<Vec<stark_tools::CodeModeCatalogItem>>) -> Vec<Source> {
    match inventory {
        None => vec![Source::new(
            "core/codemode",
            || Observed::Removed,
            // The epoch baseline still renders from stored values even
            // while the current observation is removed (upstream
            // `renderInitial` over `initial_values`).
            |value| {
                codemode_summary_from(value)
                    .map(|summary| stark_tools::codemode_instructions::catalog::render(&summary))
            },
            |_, _| None,
            |_| Some(stark_tools::codemode_instructions::REMOVED.to_string()),
        )],
        Some(items) => {
            let summary = stark_tools::codemode_instructions::catalog::summarize_default(&items);
            let lookup = stark_tools::codemode_instructions::lookup_map(&items);
            vec![Source::value(
                "core/codemode",
                serde_json::to_value(&summary).unwrap_or(Value::Null),
                |value| {
                    codemode_summary_from(value).map(|summary| {
                        stark_tools::codemode_instructions::catalog::render(&summary)
                    })
                },
                move |previous, current| {
                    let (previous, current) = (
                        codemode_summary_from(previous)?,
                        codemode_summary_from(current)?,
                    );
                    stark_tools::codemode_instructions::update(&previous, &current, &lookup)
                },
                |_| Some(stark_tools::codemode_instructions::REMOVED.to_string()),
            )]
        }
    }
}

/// `core/codemode-agents`: the agent()/llm() guide while the agents
/// extension is available, upstream `CodeModeAgents.instructions`.
/// `guide == None` reads Removed.
pub fn codemode_agents_source(guide: Option<String>) -> Vec<Source> {
    match guide {
        None => vec![Source::new(
            "core/codemode-agents",
            || Observed::Removed,
            |value| value.as_str().map(str::to_string),
            |_, _| None,
            |_| Some(stark_tools::codemode_instructions::AGENTS_REMOVED.to_string()),
        )],
        Some(text) => vec![Source::value(
            "core/codemode-agents",
            Value::String(text),
            |value| value.as_str().map(str::to_string),
            |previous, current| {
                let previous = previous.as_str().unwrap_or_default();
                let current = current.as_str().unwrap_or_default();
                if current == stark_tools::codemode_instructions::LLM_ONLY_GUIDE
                    && previous.starts_with("## agent()")
                {
                    Some(format!(
                        "agent() and agent.start() are no longer available in Code Mode scripts; llm() still is.\n\n{current}"
                    ))
                } else {
                    Some(current.to_string())
                }
            },
            |_| Some(stark_tools::codemode_instructions::AGENTS_REMOVED.to_string()),
        )],
    }
}

/// Home-memory reference guidance (upstream `opencode.home-memory`
/// registers the `files` reference): the personal-workspace
/// description, present only while the flag is enabled.
pub fn home_memory_source(harness_root: &Path) -> Vec<Source> {
    crate::plugins::ensure_home_memory_dirs(harness_root);
    let description = crate::plugins::home_memory_description(harness_root);
    vec![Source::value(
        "core/reference-guidance",
        Value::String(description),
        |v| v.as_str().map(str::to_string),
        |_, v| v.as_str().map(str::to_string),
        |_| None,
    )]
}

fn env_secret_values(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some((
                        item.get("name")?.as_str()?.to_string(),
                        item.get("scope")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Upstream `formatSecrets` (env-secret/instructions.ts), verbatim.
fn format_env_secrets(entries: &[(String, String)]) -> String {
    let mut lines = vec![
        "<env-secrets>".to_string(),
        "The following environment secrets are configured and injected automatically into shell command process.env (values are hidden and best-effort scrubbed from tool output):".to_string(),
    ];
    for (name, scope) in entries {
        lines.push(format!("  - {name} ({scope})"));
    }
    lines.push("</env-secrets>".to_string());
    lines.join("\n")
}

/// Env-secrets instruction source (upstream `core/secrets`): lists the
/// effective secret names/scopes for the project; empty reads Removed.
pub fn env_secrets_source(entries: Vec<(String, String)>) -> Vec<Source> {
    let values: Vec<Value> = entries
        .iter()
        .map(|(name, scope)| serde_json::json!({"name": name, "scope": scope}))
        .collect();
    vec![Source::new(
        "core/secrets",
        move || {
            if values.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(values.clone()))
            }
        },
        |value| Some(format_env_secrets(&env_secret_values(value))),
        |_, current| {
            Some(format!(
                "The available environment secrets have been updated:\n{}",
                format_env_secrets(&env_secret_values(current))
            ))
        },
        |_| Some("No environment secrets are currently configured.".to_string()),
    )]
}

const MACHINES_NEEDS_YOU: &str = "can't be used until someone acts on that machine or this server";

/// Upstream `render` (machine/instructions.ts), verbatim.
fn render_machines(entries: &[(String, String)]) -> String {
    let usable: Vec<String> = entries
        .iter()
        .filter(|(_, availability)| availability == "usable")
        .map(|(name, _)| name.clone())
        .collect();
    let blocked: Vec<String> = entries
        .iter()
        .filter(|(_, availability)| availability == "needs-you")
        .map(|(name, _)| name.clone())
        .collect();
    let mut lines: Vec<String> = Vec::new();
    if !usable.is_empty() {
        lines.push(format!(
            "Other machines are available: {}.",
            usable.join(", ")
        ));
        lines.push(format!(
            "Name one in a path, as in {}:/work/file, for the read, write, edit and patch tools, and as the shell tool's workdir to run a command there. Only these listed machines can be named in paths; use the shell tool (such as ssh) for any other host. A machine path is absolute or starts with ~/ for that machine's home. grep and glob cannot search another machine; run a search command there with the shell tool instead. A machine may be offline; the tool says so when it is.",
            usable[0]
        ));
    }
    if !blocked.is_empty() {
        lines.push(format!(
            "These machines {MACHINES_NEEDS_YOU}: {}.",
            blocked.join(", ")
        ));
    }
    lines.join("\n")
}

fn machine_entry_values(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some((
                        item.get("name")?.as_str()?.to_string(),
                        item.get("availability")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Machines instruction source (upstream `core/machines/v2`): lists
/// machines a tool path can name while the `machines` flag is on.
/// `entries` are `(name, availability)` pre-sorted by name.
pub fn machines_source(entries: Vec<(String, String)>) -> Vec<Source> {
    let values: Vec<Value> = entries
        .iter()
        .map(|(name, availability)| serde_json::json!({"name": name, "availability": availability}))
        .collect();
    vec![Source::new(
        "core/machines/v2",
        move || {
            if values.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(values.clone()))
            }
        },
        |value| Some(render_machines(&machine_entry_values(value))),
        |previous, current| {
            let previous = machine_entry_values(previous);
            let current = machine_entry_values(current);
            let previous_usable = previous
                .iter()
                .filter(|(_, availability)| availability == "usable")
                .count();
            let current_usable = current
                .iter()
                .filter(|(_, availability)| availability == "usable")
                .count();
            if previous_usable == 0 && current_usable > 0 {
                // First usable machine restates the whole list.
                return Some(format!(
                    "The available machines have changed. This list supersedes the previous available machines list.\n{}",
                    render_machines(&current)
                ));
            }
            Some(list_update(
                &previous,
                &current,
                |(name, _)| name.clone(),
                |before, after| before.1 != after.1,
                |items| {
                    items
                        .iter()
                        .map(|(name, availability)| {
                            if availability == "usable" {
                                name.clone()
                            } else {
                                format!("{name} ({MACHINES_NEEDS_YOU})")
                            }
                        })
                        .collect()
                },
                render_machines,
                "The available machines have changed. This list supersedes the previous available machines list.",
                "New machines are available in addition to those previously listed:",
                "The following machines have changed. Each entry replaces the previously listed machine with the same name:",
                |names| {
                    format!(
                        "The following machines are no longer available and must not be used: {}.",
                        names.join(", ")
                    )
                },
            ))
        },
        |_| {
            Some(
                "Other machines are no longer available. Do not use any previously listed machine."
                    .to_string(),
            )
        },
    )]
}

/// Computes `core/machines/v2` entries from the machine registry:
/// unpaired/incompatible → `needs-you`, everything else `usable`,
/// name-sorted (upstream `machines.list()` mapping).
pub async fn machine_entries(store: &stark_store::ChatStore) -> Vec<(String, String)> {
    if !stark_config::flags::enabled("machines") {
        return Vec::new();
    }
    let Ok(records) = store.machine_list().await else {
        return Vec::new();
    };
    let mut entries: Vec<(String, String)> = records
        .iter()
        .map(|record| {
            let paired = !record.paired_keys().is_empty() || record.paired_key.is_some();
            let availability = if !paired || record.incompatible_json.is_some() {
                "needs-you"
            } else {
                "usable"
            };
            (record.name.clone(), availability.to_string())
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// An empty source list slot (references until that concept exists):
/// reads Removed so an epoch that once held values narrates removal.
pub fn empty_source(key: &str) -> Vec<Source> {
    vec![Source::new(
        key.to_string(),
        || Observed::Removed,
        |_| None,
        |_, _| None,
        |_| None,
    )]
}

#[cfg(test)]
mod machines_source_tests {
    use super::*;

    #[test]
    fn render_machines_verbatim_lines() {
        let entries = vec![
            ("gpu".to_string(), "usable".to_string()),
            ("old".to_string(), "needs-you".to_string()),
        ];
        let text = render_machines(&entries);
        assert!(text.starts_with(
            "Other machines are available: gpu.\nName one in a path, as in gpu:/work/file,"
        ));
        assert!(text.contains(
            "These machines can't be used until someone acts on that machine or this server: old."
        ));
    }

    #[test]
    fn machines_source_key_and_delta_texts() {
        let source = machines_source(vec![("gpu".into(), "usable".into())]);
        assert_eq!(source[0].key, "core/machines/v2");
        let initial = source[0]
            .render_initial(&serde_json::json!([{"name":"gpu","availability":"usable"}]))
            .unwrap();
        assert!(initial.contains("Other machines are available: gpu."));
        // First usable restates the whole list.
        let changed = source[0]
            .render_changed(
                &serde_json::json!([{"name":"gpu","availability":"needs-you"}]),
                &serde_json::json!([{"name":"gpu","availability":"usable"}]),
            )
            .unwrap();
        assert!(changed.starts_with("The available machines have changed. This list supersedes"));
        let removed = source[0]
            .render_removed(&serde_json::json!([{"name":"gpu","availability":"usable"}]))
            .unwrap();
        assert_eq!(
            removed,
            "Other machines are no longer available. Do not use any previously listed machine."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_source(key: &str, value: &str) -> Vec<Source> {
        let value = value.to_string();
        vec![Source::new(
            key.to_string(),
            move || Observed::Value(Value::String(value.clone())),
            |v| v.as_str().map(|text| format!("initial:{text}")),
            |_, v| v.as_str().map(|text| format!("changed:{text}")),
            |_| Some("removed".to_string()),
        )]
    }

    #[test]
    fn canonical_json_sorts_keys_and_hash_is_stable() {
        let value = json!({"b": [1, {"d": true, "a": null}], "a": "x"});
        assert_eq!(
            canonical_json(&value),
            r#"{"a":"x","b":[1,{"a":null,"d":true}]}"#
        );
        assert_eq!(
            hash(&value),
            hash(&json!({"a": "x", "b": [1, {"a": null, "d": true}]}))
        );
        assert_ne!(
            hash(&value),
            hash(&json!({"a": "y", "b": [1, {"a": null, "d": true}]}))
        );
    }

    #[test]
    fn diff_blocks_unavailable_initialization_and_skips_unchanged() {
        let list = combine(vec![text_source("core/date", "today")]).unwrap();
        let observed = read_all(&list);
        let admission = diff(&observed, None).unwrap();
        assert_eq!(admission.current["core/date"], hash(&json!("today")));
        // Unchanged values produce no delta.
        let again = diff(&observed, Some(&admission.current)).unwrap();
        assert!(again.delta.is_empty());
        // Removed only deltas when previously present.
        let removed_observed = vec![("core/date".to_string(), Observed::Removed)];
        let removed = diff(&removed_observed, Some(&admission.current)).unwrap();
        assert_eq!(removed.delta["core/date"], "removed");
        let removed_absent = diff(&removed_observed, Some(&BTreeMap::new())).unwrap();
        assert!(removed_absent.delta.is_empty());
        // Unavailable blocks first initialization only.
        let blocked = diff(&[("core/date".to_string(), Observed::Unavailable)], None);
        assert_eq!(blocked.unwrap_err(), vec!["core/date".to_string()]);
        let kept = diff(
            &[("core/date".to_string(), Observed::Unavailable)],
            Some(&admission.current),
        )
        .unwrap();
        assert!(kept.delta.is_empty());
        assert_eq!(kept.current, admission.current);
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        let duplicate = combine(vec![
            text_source("core/date", "a"),
            text_source("core/date", "b"),
        ]);
        assert!(duplicate.is_err());
    }

    #[test]
    fn render_initial_and_update_follow_delta() {
        let list = combine(vec![text_source("core/date", "today")]).unwrap();
        let values = BTreeMap::from([("core/date".to_string(), json!("today"))]);
        let initial = render_initial(&list, &values);
        assert_eq!(initial[0].text, "initial:today");
        assert_eq!(join(&initial), "initial:today");

        let delta = BTreeMap::from([("core/date".to_string(), Some(json!("tomorrow")))]);
        assert_eq!(render_update(&list, &values, &delta), "changed:tomorrow");
        let removed_delta = BTreeMap::from([("core/date".to_string(), None)]);
        assert_eq!(render_update(&list, &values, &removed_delta), "removed");
    }

    #[test]
    fn skill_guidance_renders_available_skills_xml() {
        let list = skill_guidance_source(vec![
            (
                "review".to_string(),
                "Review".to_string(),
                "Review code.".to_string(),
            ),
            (
                "plan".to_string(),
                "Plan".to_string(),
                "Make plans.".to_string(),
            ),
        ]);
        let observed = read_all(&list);
        let admission = diff(&observed, None).unwrap();
        let values: BTreeMap<String, Value> = admission
            .blobs
            .iter()
            .map(|(hash, value)| (hash.clone(), value.clone()))
            .collect();
        let by_key = BTreeMap::from([(
            "core/skill-guidance".to_string(),
            values[&admission.current["core/skill-guidance"]].clone(),
        )]);
        let rendered = render_initial(&list, &by_key);
        assert!(rendered[0].text.contains("<available_skills>"));
        assert!(rendered[0].text.contains("<id>plan</id>"));
        // Sorted by id at selection time: plan before review in the source
        // construction above was review-first; selection sorts, so render
        // order here follows construction. The source builder contract is
        // sorted input.
    }

    #[test]
    fn empty_skill_guidance_reads_removed() {
        let list = skill_guidance_source(Vec::new());
        assert_eq!(read_all(&list)[0].1, Observed::Removed);
    }

    #[test]
    fn agent_source_renders_selected_and_inactive_texts() {
        let list = agent_source("developer", "Developer", Some("Write code."));
        let observed = read_all(&list);
        let Observed::Value(value) = &observed[0].1 else {
            panic!("expected value");
        };
        assert_eq!(
            list[0].render_initial(value).unwrap(),
            "You are the Developer agent. Follow these instructions while you are the Developer agent:\n\nWrite code."
        );
        assert_eq!(
            list[0].render_removed(value).unwrap(),
            "You are no longer the Developer agent. Stop following the instructions you were given as the Developer agent. Keep following anything the user asked for."
        );
        let empty = agent_source("developer", "Developer", None);
        assert_eq!(read_all(&empty)[0].1, Observed::Removed);
    }

    #[test]
    fn discovery_prefers_agents_then_claude_and_bounds_size() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();
        let names = filenames(true);
        let (files, unavailable) = discover_up(dir.path(), None, &names, None);
        assert!(!unavailable);
        assert_eq!(files.len(), 1);
        assert!(files[0].content.contains("claude rules"));
        std::fs::write(dir.path().join("AGENTS.md"), "agents rules").unwrap();
        let (files, _) = discover_up(dir.path(), None, &names, None);
        assert!(files[0].content.contains("agents rules"));
        // Oversized files are skipped, not truncated.
        std::fs::write(dir.path().join("AGENTS.md"), "x".repeat(MAX_BYTES + 1)).unwrap();
        assert_eq!(read_file(&dir.path().join("AGENTS.md"), "AGENTS.md"), None);
    }

    #[test]
    fn configured_instruction_globs_resolve_upward_sorted_and_deduped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let nested = root.join("sub").join("deep");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("docs").join("b.md"), "B").unwrap();
        std::fs::write(root.join("docs").join("a.md"), "A").unwrap();
        std::fs::write(nested.join("note.md"), "N").unwrap();
        let docs = vec![stark_config::document::ConfigEntry {
            source: "test".to_string(),
            value: serde_json::json!({
                "instructions": ["docs/*.md", "docs/*.md", "**/note.md"]
            }),
        }];
        let (files, unavailable) = configured_instruction_files(&docs, &nested, &root);
        assert!(!unavailable);
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(files[0].path.ends_with("a.md") && files[0].content == "A");
        assert!(files[1].path.ends_with("b.md") && files[1].content == "B");
        assert!(files[2].path.ends_with("note.md") && files[2].content == "N");

        // Depth-accurate (upstream `glob` scan semantics): a bare
        // `*.md` pattern matches only direct children of each searched
        // ancestor, never `docs/a.md` from the root.
        std::fs::write(root.join("top.md"), "T").unwrap();
        let docs = vec![stark_config::document::ConfigEntry {
            source: "test".to_string(),
            value: serde_json::json!({"instructions": ["*.md"]}),
        }];
        let (files, unavailable) = configured_instruction_files(&docs, &nested, &root);
        assert!(!unavailable);
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(files.iter().any(|file| file.path.ends_with("top.md")));
        assert!(files.iter().any(|file| file.path.ends_with("note.md")));
        assert!(!files.iter().any(|file| file.path.ends_with("a.md")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configured_instruction_url_fetches_content() {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = Router::new().route("/rules.md", get(|| async { "remote rules" }));
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let url = format!("http://{address}/rules.md?cfg=instruction-url-test");
        let docs = vec![stark_config::document::ConfigEntry {
            source: "test-url".to_string(),
            value: serde_json::json!({"instructions": [url]}),
        }];
        let (files, unavailable) = configured_instruction_files(&docs, dir.path(), dir.path());
        assert!(!unavailable);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, url);
        assert_eq!(files[0].content, "remote rules");
    }

    #[test]
    fn unified_diff_produces_hunks() {
        let before = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
        let after = "one\ntwo\nTHREE\nfour\nfive\nsix\nseven\n";
        let patch = unified_diff(before, after, "AGENTS.md");
        assert!(patch.starts_with("@@ -1,6 +1,6 @@"), "{patch}");
        assert!(patch.contains("-three"), "{patch}");
        assert!(patch.contains("+THREE"), "{patch}");
        assert!(patch.contains(" two"), "{patch}");
    }
}
