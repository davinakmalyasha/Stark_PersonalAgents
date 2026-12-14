//! Project references — ports of upstream
//! `packages/core/src/reference.ts`, `repository.ts` (parse/cache
//! path), `config/plugin/reference.ts` (resolve), and
//! `reference/instructions.ts` (guidance source).
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/repository-cache.ts):
//! materialization is a plain git clone/fetch/reset under
//! `.deep_agents/repos` with a 24h marker throttle instead of the
//! shared RepositoryCache locking/daily machinery; refresh runs on
//! a detached thread instead of a supervised fiber.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::{Value, json};

use crate::instructions::{Observed, Source};

// ---------------------------------------------------------------------------
// Repository parsing (upstream repository.ts)

#[derive(Debug, Clone, PartialEq)]
pub struct RepoRef {
    pub host: String,
    pub path: String,
    pub segments: Vec<String>,
    pub repo: String,
    pub remote: String,
    pub label: String,
    pub protocol: Option<String>,
}

impl RepoRef {
    pub fn is_file(&self) -> bool {
        self.protocol.as_deref() == Some("file:")
    }
    pub fn is_remote(&self) -> bool {
        !self.is_file()
    }
}

fn trim_git_suffix(input: &str) -> String {
    input.strip_suffix(".git").unwrap_or(input).to_string()
}

fn parts(input: &str) -> Vec<String> {
    input
        .split('/')
        .map(|item| trim_git_suffix(item.trim()))
        .filter(|item| !item.is_empty())
        .collect()
}

fn safe_segment(input: &str) -> bool {
    input != "."
        && input != ".."
        && !input.contains(':')
        && !input
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\')
}

fn safe_host(input: &str) -> bool {
    !input.is_empty() && !input.starts_with('-') && input.split(':').all(safe_segment)
}

fn host_like(input: &str) -> bool {
    input.contains('.') || input.contains(':') || input == "localhost"
}

fn github_remote(pathname: &str) -> String {
    match std::env::var("OPENCODE_REPO_CLONE_GITHUB_BASE_URL") {
        Ok(base) if !base.is_empty() => {
            let base = if base.ends_with('/') {
                base
            } else {
                format!("{base}/")
            };
            format!("{base}{pathname}.git")
        }
        _ => format!("https://github.com/{pathname}.git"),
    }
}

fn build_remote(
    host: &str,
    segments: Vec<String>,
    remote: Option<String>,
    protocol: Option<String>,
) -> Option<RepoRef> {
    let segments: Vec<String> = segments
        .into_iter()
        .map(|s| trim_git_suffix(&s))
        .filter(|s| !s.is_empty())
        .collect();
    if !safe_host(host) || segments.is_empty() || segments.iter().any(|s| !safe_segment(s)) {
        return None;
    }
    let host = host.to_lowercase();
    let repository_path = segments.join("/");
    let remote = remote.unwrap_or_else(|| {
        if host == "github.com" {
            github_remote(&repository_path)
        } else {
            format!("https://{host}/{repository_path}.git")
        }
    });
    let label = if host == "github.com" && segments.len() == 2 {
        repository_path.clone()
    } else {
        format!("{host}/{repository_path}")
    };
    Some(RepoRef {
        repo: segments.last().cloned().unwrap_or_default(),
        host,
        path: repository_path,
        segments,
        remote,
        label,
        protocol,
    })
}

fn build_file(url: &url::Url, remote: &str) -> Option<RepoRef> {
    let file_path = url.to_file_path().ok()?;
    let normalized = file_path.to_string_lossy().replace('\\', "/");
    let segments: Vec<String> = normalized
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches(':').to_string())
        .collect();
    if segments.is_empty() {
        return None;
    }
    Some(RepoRef {
        repo: trim_git_suffix(segments.last()?),
        host: "file".to_string(),
        path: normalized.clone(),
        segments,
        remote: remote.to_string(),
        label: normalized,
        protocol: Some("file:".to_string()),
    })
}

fn normalize_input(input: &str) -> String {
    let trimmed = input.trim().strip_prefix("git+").unwrap_or(input.trim());
    let no_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    no_fragment.trim_end_matches('/').to_string()
}

/// Upstream `Repository.parse`.
pub fn parse_repository(input: &str) -> Option<RepoRef> {
    let cleaned = normalize_input(input);
    if cleaned.is_empty() {
        return None;
    }
    if let Some(rest) = cleaned.strip_prefix("github:") {
        let segs: Vec<&str> = rest.split('/').collect();
        if segs.len() == 2
            && !segs
                .iter()
                .any(|s| s.is_empty() || s.chars().any(char::is_whitespace))
        {
            return build_remote(
                "github.com",
                segs.iter().map(|s| s.to_string()).collect(),
                None,
                None,
            );
        }
    }
    if !cleaned.contains("://") {
        // scp-like [user@]host:path
        let scp = cleaned.split_once(':');
        let is_scp = match scp {
            Some((before, after)) => {
                !before.is_empty()
                    && !after.is_empty()
                    && !before.contains('/')
                    && !before.chars().any(char::is_whitespace)
            }
            None => false,
        };
        if is_scp {
            let (before, after) = scp.unwrap();
            let host = before.rsplit('@').next().unwrap_or(before);
            return build_remote(host, parts(after), Some(cleaned.clone()), None);
        }
        let direct = parts(&cleaned);
        if direct.len() >= 2 && host_like(&direct[0]) {
            let host = direct[0].clone();
            return build_remote(&host, direct[1..].to_vec(), None, None);
        }
        if direct.len() == 2 {
            return build_remote("github.com", direct, None, None);
        }
        return None;
    }
    let url = url::Url::parse(&cleaned).ok()?;
    if url.scheme() == "file" {
        return build_file(&url, &cleaned);
    }
    let segments = parts(url.path());
    let host = url.host_str().unwrap_or_default().to_string();
    let remote = if host == "github.com" {
        github_remote(&segments.join("/"))
    } else {
        cleaned.clone()
    };
    build_remote(
        &host,
        segments,
        Some(remote),
        Some(format!("{}:", url.scheme())),
    )
}

pub fn validate_branch(branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.contains("..")
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'))
        && !branch.is_empty()
}

fn percent_encode_segment(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Upstream `Repository.cachePath`.
pub fn cache_path(root: &Path, reference: &RepoRef, branch: Option<&str>) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in reference.host.split(':') {
        path.push(part);
    }
    for segment in &reference.segments {
        path.push(segment);
    }
    if let Some(branch) = branch {
        let mut text = path.to_string_lossy().to_string();
        text.push('@');
        text.push_str(&percent_encode_segment(branch));
        PathBuf::from(text)
    } else {
        path
    }
}

// ---------------------------------------------------------------------------
// Config resolution (upstream config/plugin/reference.ts)

#[derive(Debug, Clone, PartialEq)]
pub enum ReferenceSource {
    Local {
        path: String,
        description: Option<String>,
        hidden: Option<bool>,
    },
    Git {
        repository: String,
        branch: Option<String>,
        description: Option<String>,
        hidden: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceInfo {
    pub name: String,
    pub path: String,
    pub description: Option<String>,
    pub hidden: Option<bool>,
    pub source: ReferenceSource,
}

fn valid_alias(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c == '/' || c == ',' || c == '`' || c.is_whitespace())
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn local_path(directory: &Path, value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        directory.join(path)
    }
}

fn is_local_entry(entry: &Value) -> bool {
    match entry {
        Value::String(text) => {
            text.starts_with('.') || text.starts_with('/') || text.starts_with('~')
        }
        Value::Object(map) => map.contains_key("path"),
        _ => false,
    }
}

/// Resolves the reference sources for a location from its config
/// documents (plugin transform semantics: later documents win per
/// name). `documents` are `(source path, parsed document)` in load
/// order; a missing path falls back to `directory`.
pub fn resolved_sources(
    documents: &[(String, Value)],
    directory: &Path,
) -> BTreeMap<String, ReferenceSource> {
    let mut resolved: BTreeMap<String, ReferenceSource> = BTreeMap::new();
    for (source, document) in documents {
        let Some(references) = document.get("references").and_then(Value::as_object) else {
            continue;
        };
        let doc_dir = if source.is_empty() {
            directory.to_path_buf()
        } else {
            Path::new(source)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| directory.to_path_buf())
        };
        for (name, entry) in references {
            if !valid_alias(name) {
                continue;
            }
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            let hidden = entry.get("hidden").and_then(Value::as_bool);
            let source = if is_local_entry(entry) {
                let raw = entry
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        entry
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                ReferenceSource::Local {
                    path: local_path(&doc_dir, &raw)
                        .to_string_lossy()
                        .replace('\\', "/"),
                    description,
                    hidden,
                }
            } else {
                ReferenceSource::Git {
                    repository: entry
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| {
                            entry
                                .get("repository")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default(),
                    branch: entry
                        .get("branch")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    description,
                    hidden,
                }
            };
            resolved.insert(name.clone(), source);
        }
    }
    resolved
}

pub fn repos_root(harness_root: &Path) -> PathBuf {
    harness_root.join(".deep_agents").join("repos")
}

/// Reference infos for a location (upstream `Reference.list`):
/// local paths as-is; git sources by parsed remote (unparseable or
/// file remotes and invalid branches drop out, like upstream).
pub fn list_references(
    documents: &[(String, Value)],
    directory: &Path,
    harness_root: &Path,
) -> Vec<ReferenceInfo> {
    let root = repos_root(harness_root);
    resolved_sources(documents, directory)
        .into_iter()
        .filter_map(|(name, source)| {
            let path = match &source {
                ReferenceSource::Local { path, .. } => path.clone(),
                ReferenceSource::Git {
                    repository, branch, ..
                } => {
                    let parsed = parse_repository(repository)?;
                    if !parsed.is_remote() {
                        return None;
                    }
                    if let Some(branch) = branch
                        && !validate_branch(branch)
                    {
                        return None;
                    }
                    cache_path(&root, &parsed, branch.as_deref())
                        .to_string_lossy()
                        .replace('\\', "/")
                }
            };
            let (description, hidden) = match &source {
                ReferenceSource::Local {
                    description,
                    hidden,
                    ..
                } => (description.clone(), *hidden),
                ReferenceSource::Git {
                    description,
                    hidden,
                    ..
                } => (description.clone(), *hidden),
            };
            Some(ReferenceInfo {
                name,
                path,
                description,
                hidden,
                source,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Materialization (upstream RepositoryCache.ensure, simplified)

const REFRESH_MARKER: &str = ".stark-reference-fetched";
const REFRESH_TTL_SECS: i64 = 24 * 60 * 60;

fn run_git(args: &[&str], cwd: Option<&Path>) -> bool {
    let mut command = std::process::Command::new("git");
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn marker_stale(dir: &Path) -> bool {
    let marker = dir.join(REFRESH_MARKER);
    match std::fs::metadata(&marker) {
        Ok(metadata) => metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|mtime| {
                chrono::Utc::now().timestamp() - mtime.as_secs() as i64 > REFRESH_TTL_SECS
            }),
        Err(_) => true,
    }
}

fn materialize(info: &ReferenceInfo) {
    let ReferenceSource::Git {
        repository, branch, ..
    } = &info.source
    else {
        return;
    };
    let dir = PathBuf::from(&info.path);
    if dir.join(".git").exists() {
        if !marker_stale(&dir) {
            return;
        }
        if !run_git(&["fetch", "--quiet", "origin"], Some(&dir)) {
            tracing::warn!(name = %info.name, "failed to materialize reference (fetch)");
            return;
        }
        let target = branch
            .as_deref()
            .map(|b| format!("origin/{b}"))
            .unwrap_or_else(|| "origin/HEAD".to_string());
        if run_git(&["reset", "--quiet", "--hard", &target], Some(&dir)) {
            let _ = std::fs::write(dir.join(REFRESH_MARKER), "");
        } else {
            tracing::warn!(name = %info.name, "failed to materialize reference (reset)");
        }
        return;
    }
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut args = vec!["clone", "--quiet", repository];
    if let Some(branch) = branch {
        args.push("--branch");
        args.push(branch);
    }
    args.push(&info.path);
    if run_git(&args, None) {
        let _ = std::fs::write(dir.join(REFRESH_MARKER), "");
    } else {
        tracing::warn!(name = %info.name, "failed to materialize reference (clone)");
    }
}

fn last_refresh() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

/// Fire-and-forget refresh of git references (upstream forks the
/// refresh on transform-notify; the daily marker throttles rework).
pub fn refresh_async(references: Vec<ReferenceInfo>) {
    let due = {
        let mut last = last_refresh().lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let stale = last.is_none_or(|t| now.duration_since(t).as_secs() >= 3600);
        if stale {
            *last = Some(now);
        }
        stale
    };
    if !due
        || !references
            .iter()
            .any(|r| matches!(r.source, ReferenceSource::Git { .. }))
    {
        return;
    }
    std::thread::spawn(move || {
        for info in &references {
            materialize(info);
        }
    });
}

// ---------------------------------------------------------------------------
// Instruction source (upstream reference/instructions.ts)

fn summary_entries(summaries: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    for summary in summaries {
        lines.push("  <reference>".to_string());
        lines.push(format!(
            "    <name>{}</name>",
            summary.get("name").and_then(Value::as_str).unwrap_or("")
        ));
        lines.push(format!(
            "    <path>{}</path>",
            summary.get("path").and_then(Value::as_str).unwrap_or("")
        ));
        if let Some(description) = summary.get("description").and_then(Value::as_str) {
            lines.push(format!("    <description>{description}</description>"));
        }
        lines.push("  </reference>".to_string());
    }
    lines
}

fn render_summaries(summaries: &[Value]) -> String {
    let mut lines = vec![
        "Project references provide additional directories that can be accessed when relevant."
            .to_string(),
        "<available_references>".to_string(),
    ];
    lines.extend(summary_entries(summaries));
    lines.push("</available_references>".to_string());
    lines.join("\n")
}

fn summaries_of(references: &[ReferenceInfo]) -> Vec<Value> {
    let mut described: Vec<&ReferenceInfo> = references
        .iter()
        .filter(|r| r.description.is_some())
        .collect();
    described.sort_by(|a, b| a.name.cmp(&b.name));
    described
        .into_iter()
        .map(|r| {
            json!({
                "name": r.name,
                "path": r.path,
                "description": r.description,
            })
        })
        .collect()
}

/// `core/reference-guidance` instruction source for a location.
pub fn reference_guidance_source(workspace: &Path, harness_root: &Path) -> Vec<Source> {
    let workspace = workspace.to_path_buf();
    let harness_root = harness_root.to_path_buf();
    vec![Source::new(
        "core/reference-guidance",
        move || {
            let entries = stark_config::document::load_documents(&harness_root, Some(&workspace));
            let documents: Vec<(String, Value)> = entries
                .into_iter()
                .map(|entry| (entry.source, entry.value))
                .collect();
            let references = list_references(&documents, &workspace, &harness_root);
            refresh_async(references.clone());
            let summaries = summaries_of(&references);
            if summaries.is_empty() {
                Observed::Removed
            } else {
                Observed::Value(Value::Array(summaries))
            }
        },
        |value| {
            value
                .as_array()
                .map(|summaries| render_summaries(summaries))
        },
        |previous, current| {
            let (Some(previous), Some(current)) = (previous.as_array(), current.as_array()) else {
                return None;
            };
            let key = |v: &Value| {
                v.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let changed_entry = |old: &Value, new: &Value| {
                old.get("path") != new.get("path")
                    || old.get("description") != new.get("description")
            };
            let added: Vec<Value> = current
                .iter()
                .filter(|entry| !previous.iter().any(|old| key(old) == key(entry)))
                .cloned()
                .collect();
            let changed: Vec<Value> = current
                .iter()
                .filter_map(|entry| {
                    previous
                        .iter()
                        .find(|old| key(old) == key(entry))
                        .filter(|old| changed_entry(old, entry))
                        .map(|_| entry.clone())
                })
                .collect();
            let removed: Vec<String> = previous
                .iter()
                .filter(|old| !current.iter().any(|entry| key(entry) == key(old)))
                .map(key)
                .collect();
            if added.is_empty() && changed.is_empty() && removed.is_empty() {
                return Some(format!(
                    "The available project references have changed. This list supersedes the previous reference list.\n{}",
                    render_summaries(current)
                ));
            }
            let mut lines: Vec<String> = Vec::new();
            if !added.is_empty() {
                lines.push(
                    "New project references are available in addition to those previously listed:"
                        .to_string(),
                );
                lines.extend(summary_entries(&added));
            }
            if !changed.is_empty() {
                lines.push(
                    "The following project references have changed. Each entry replaces the previously listed reference with the same name:"
                        .to_string(),
                );
                lines.extend(summary_entries(&changed));
            }
            if !removed.is_empty() {
                lines.push(format!(
                    "The following project references are no longer available and must not be used: {}.",
                    removed.join(", ")
                ));
            }
            Some(lines.join("\n"))
        },
        |_| {
            Some(
                "Project reference guidance is no longer available. Do not use previously listed references."
                    .to_string(),
            )
        },
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repository_forms() {
        let gh = parse_repository("owner/repo").unwrap();
        assert_eq!(gh.host, "github.com");
        assert_eq!(gh.remote, "https://github.com/owner/repo.git");
        let scp = parse_repository("git@gitlab.example.com:group/sub/repo.git").unwrap();
        assert_eq!(scp.host, "gitlab.example.com");
        assert_eq!(scp.path, "group/sub/repo");
        let url = parse_repository("https://github.com/a/b").unwrap();
        assert_eq!(url.path, "a/b");
        // Upstream buildRemote accepts any non-empty segment list.
        assert_eq!(parse_repository("https://github.com/a").unwrap().path, "a");
        assert!(parse_repository("C:\\some\\local\\path").is_none());
        assert!(parse_repository("file:///C:/some/repo").unwrap().is_file());
        assert!(validate_branch("feat/x-1.2"));
        assert!(!validate_branch("-rf"));
        assert!(!validate_branch("a/../b"));
    }

    #[test]
    fn cache_path_shapes() {
        let parsed = parse_repository("owner/repo").unwrap();
        let base = cache_path(Path::new("/repos"), &parsed, None);
        assert_eq!(base, PathBuf::from("/repos/github.com/owner/repo"));
        let branched = cache_path(Path::new("/repos"), &parsed, Some("feat/x"));
        assert!(branched.to_string_lossy().ends_with("repo@feat%2Fx"));
    }

    #[test]
    fn resolves_documents_low_to_high() {
        let dir = Path::new("/work/proj");
        let docs = vec![
            (
                "/work/proj/opencode.json".to_string(),
                json!({"references": {
                    "local-lib": {"path": "../lib", "description": "Local lib"},
                    "docs": "https://github.com/acme/docs.git",
                    "bad/name": {"path": "/x"},
                }}),
            ),
            (
                "/work/proj/.opencode/opencode.json".to_string(),
                json!({"references": {
                    "local-lib": {"path": "/abs/lib"},
                }}),
            ),
        ];
        let sources = resolved_sources(&docs, dir);
        assert_eq!(sources.len(), 2);
        match &sources["local-lib"] {
            ReferenceSource::Local { path, .. } => assert_eq!(path, "/abs/lib"),
            other => panic!("expected local override, got {other:?}"),
        }
        assert!(matches!(sources["docs"], ReferenceSource::Git { .. }));

        let infos = list_references(&docs, dir, Path::new("/harness"));
        assert_eq!(infos.len(), 2);
        let docs_info = infos.iter().find(|i| i.name == "docs").unwrap();
        assert!(docs_info.path.contains("github.com/acme/docs"));
    }
}
