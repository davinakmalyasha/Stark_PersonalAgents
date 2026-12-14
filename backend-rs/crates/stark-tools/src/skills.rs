//! DeepSeek Harness-compatible skill catalog and loader.
//!
//! Skills are directories under `.agents/skills/<name>/SKILL.md`. The catalog
//! is injected into the system prompt; the full file is loaded only when the
//! model calls the `skill` tool.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{ToolContext, ToolOutcome};

/// The skill body without frontmatter (upstream `Info.content`).
fn skill_body(text: &str) -> &str {
    let stripped = text.trim_start_matches('\u{feff}').trim_start();
    if !stripped.starts_with("---") {
        return text;
    }
    let mut seen_open = false;
    let mut offset = 0;
    for chunk in stripped.split_inclusive('\n') {
        offset += chunk.len();
        if !seen_open {
            seen_open = true;
            continue;
        }
        if chunk.trim() == "---" {
            return &stripped[offset..];
        }
    }
    text
}

/// Built-in skills (upstream `opencode.skill` plugin): the `opencode`
/// index skill and the `report` issue skill. Stark adaptations are
/// documented in `builtin_skills/`: the index is repo-local (upstream
/// points at opencode.ai docs), and `report` targets this repo with a
/// runtime diagnostics snapshot appended at registration time.
const BUILTIN_OPENCODE_CONTENT: &str = include_str!("builtin_skills/opencode.md");
const BUILTIN_REPORT_CONTENT: &str = include_str!("builtin_skills/report.md");
const BUILTIN_API_CONTENT: &str = include_str!("builtin_skills/opencode/api.md");

pub const BUILTIN_OPENCODE_DESCRIPTION: &str = "Use this skill for any question about Stark itself, including how it works, using or configuring it, troubleshooting it, developing plugins or integrations, using the server or API, and contributing to the codebase. Also use it for Stark agents, commands, skills, tools, permissions, MCP servers, providers, models, themes, keybinds, formatters, and the Rune desktop app.";
pub const BUILTIN_REPORT_DESCRIPTION: &str = "Use when the user wants to report a Stark issue or bug. Collect standard diagnostics, add user-specific reproduction context, and publish the issue with GitHub CLI.";

struct BuiltinSkill {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    content: String,
    files: Vec<PathBuf>,
}

fn report_diagnostics_snapshot() -> String {
    let emulated = cfg!(target_os = "windows")
        && std::env::consts::ARCH == "x86_64"
        && std::env::var("PROCESSOR_IDENTIFIER")
            .is_ok_and(|value| value.to_ascii_lowercase().starts_with("arm"));
    let os = format!(
        "{} {} ({} {})",
        std::env::consts::OS,
        std::env::var("OS").unwrap_or_default(),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let terminal = std::env::var("TERM_PROGRAM")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("TERM").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "unknown".to_string());
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("COMSPEC").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "unknown".to_string());
    [
        BUILTIN_REPORT_CONTENT.trim_end().to_string(),
        String::new(),
        "## Runtime Diagnostics Snapshot".to_string(),
        String::new(),
        "These values were captured when the built-in report skill was registered. Verify them before publishing.".to_string(),
        String::new(),
        format!("- Stark version: {}", env!("CARGO_PKG_VERSION")),
        format!("- install/channel: {}", stark_config::flags::channel()),
        format!(
            "- OS: {}{}",
            os,
            if emulated { ", emulated on ARM64" } else { "" }
        ),
        format!("- Terminal: {terminal}"),
        format!("- Shell: {shell}"),
        "- Active plugins: internal (goal, optimize, verbosity, identity, warming, home-memory, fork-notice, tool-input-repair)".to_string(),
        "- Log directory: unavailable".to_string(),
    ]
    .join("\n")
}

fn builtin_skills() -> Vec<BuiltinSkill> {
    // The API section describes `opencode://` fetch, which only the
    // local environment has (upstream gates on the same flag).
    let api_enabled = stark_config::flags::enabled("opencode_api");
    let mut opencode_content = BUILTIN_OPENCODE_CONTENT.trim_end().to_string();
    let mut files: Vec<PathBuf> = Vec::new();
    if api_enabled {
        opencode_content.push_str("\n\n");
        opencode_content.push_str(BUILTIN_API_CONTENT.trim_end());
        files = vec![PathBuf::from("api.md"), PathBuf::from("api.ts")];
    }
    vec![
        BuiltinSkill {
            id: "opencode",
            name: "OpenCode",
            description: BUILTIN_OPENCODE_DESCRIPTION,
            content: opencode_content,
            files,
        },
        BuiltinSkill {
            id: "report",
            name: "Report",
            description: BUILTIN_REPORT_DESCRIPTION,
            content: report_diagnostics_snapshot(),
            files: Vec::new(),
        },
    ]
}

/// Upstream `Skill.toModelOutput`: the `<skill_content>` wrapper the skill
/// tool returns. Files are the skill directory's files (excluding
/// SKILL.md), sorted, sampled to ten.
fn skill_model_output(name: &str, body: &str, directory: &Path, files: &[PathBuf]) -> String {
    let mut lines = vec![
        format!("<skill_content name=\"{name}\">"),
        format!("# Skill: {name}"),
        String::new(),
        body.trim().to_string(),
        String::new(),
        format!("Base directory for this skill: {}", directory.display()),
        "Relative paths in this skill (e.g., scripts/, reference/) are relative to this base directory.".to_string(),
        "Note: file list is sampled.".to_string(),
        String::new(),
        "<skill_files>".to_string(),
    ];
    for file in files {
        lines.push(format!("<file>{}</file>", file.display()));
    }
    lines.push("</skill_files>".to_string());
    lines.push("</skill_content>".to_string());
    lines.join("\n")
}

fn skill_files(directory: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 8 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_real_dir(&path) {
                walk(&path, out, depth + 1);
            } else if is_real_file(&path) && path.file_name().is_some_and(|name| name != "SKILL.md")
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(directory, &mut out, 0);
    out.sort();
    out.truncate(10);
    out
}

/// Skills are instructions from the workspace. Reject symlinked entries in
/// every root: a cloned repo must not be able to point `SKILL.md` at an
/// arbitrary host file.
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn roots(ctx: &ToolContext) -> Vec<PathBuf> {
    let mut roots = vec![
        ctx.workspace.join(".agents").join("skills"),
        ctx.harness_root.join(".agents").join("skills"),
        ctx.harness_root.join(".deep_agents").join("skills"),
    ];
    roots.sort();
    roots.dedup();
    roots
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '"' || character == '\'')
        .to_string()
}

fn parse_frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let trimmed = text.trim_start();
    if !trimmed.starts_with("---") {
        return fields;
    }
    let mut lines = trimmed.lines();
    lines.next();
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        fields.insert(key.trim().to_ascii_lowercase(), unquote(value));
    }
    fields
}

fn fallback_description(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("---") {
            continue;
        }
        return line.chars().take(160).collect();
    }
    String::new()
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub source: String,
    pub sha256: String,
}

async fn read_skill(path: &Path) -> Option<(String, String, String, String)> {
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    if let Some(parent) = path.parent() {
        let metadata = tokio::fs::symlink_metadata(parent).await.ok()?;
        if !metadata.file_type().is_dir() {
            return None;
        }
    }
    let text = tokio::fs::read_to_string(path).await.ok()?;
    use sha2::{Digest, Sha256};
    let sha256 = format!("{:x}", Sha256::digest(text.as_bytes()));
    let fields = parse_frontmatter(&text);
    let name = fields
        .get("name")
        .cloned()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            path.parent()
                .and_then(|parent| parent.file_name())
                .map(|name| name.to_string_lossy().to_string())
        })?;
    let description = fields
        .get("description")
        .cloned()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback_description(&text));
    Some((name, description, text, sha256))
}

/// Discovered skill names, sync, for agent-definition validation.
pub fn skill_names(workspace: &Path, harness_root: &Path) -> Vec<String> {
    let mut roots = vec![
        workspace.join(".agents").join("skills"),
        harness_root.join(".agents").join("skills"),
        harness_root.join(".deep_agents").join("skills"),
    ];
    roots.sort();
    roots.dedup();
    let mut names = std::collections::BTreeSet::new();
    for root in roots {
        if !is_real_dir(&root) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            let skill_path = path.join("SKILL.md");
            if !is_real_file(&skill_path) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&skill_path) else {
                continue;
            };
            let fields = parse_frontmatter(&text);
            let name = fields
                .get("name")
                .cloned()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().to_string())
                });
            if let Some(name) = name {
                names.insert(name);
            }
        }
    }
    for (id, _) in mcp_virtual_skills() {
        names.insert(id);
    }
    for builtin in builtin_skills() {
        names.insert(builtin.id.to_string());
    }
    names.into_iter().collect()
}

pub async fn catalog_block_for(workspace: &Path, harness_root: &Path) -> Option<String> {
    catalog_block_for_agent(workspace, harness_root, None).await
}

/// Discovered skills with the source root and content hash. Used by preview
/// and audit; the prompt catalog only needs name/description.
/// MCP virtual skill ids (upstream `opencode.mcp.skill` `ids()`):
/// `<server>:<name>`, same-named skills of one server disambiguated
/// by trailing URI path segments joined with `.`, then by uri hash.
fn mcp_virtual_skills() -> Vec<(String, Value)> {
    let Some(manager) = crate::McpManager::global() else {
        return Vec::new();
    };
    let served = manager.mcp_skills();
    if served.is_empty() {
        return Vec::new();
    }
    let label = |server: &str| server.replace('/', "%2F").replace('\\', "%5C");
    let segments = |uri: &str| -> Vec<String> {
        let stripped = match uri.find("://") {
            Some(index) => &uri[index + 3..],
            None => uri,
        };
        let stripped = stripped.strip_suffix("/SKILL.md").unwrap_or(stripped);
        stripped.split('/').map(str::to_string).collect()
    };
    let base_id = |entry: &Value| -> String {
        let server = entry.get("server").and_then(Value::as_str).unwrap_or("");
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        format!("{}:{}", label(server), name)
    };
    let mut groups: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    for entry in served {
        groups.entry(base_id(&entry)).or_default().push(entry);
    }
    let mut out: Vec<(String, Value)> = Vec::new();
    for (base, group) in groups {
        if group.len() == 1 {
            out.push((base, group.into_iter().next().unwrap()));
            continue;
        }
        let server = group[0]
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let uri_segments: Vec<Vec<String>> = group
            .iter()
            .map(|entry| segments(entry.get("uri").and_then(Value::as_str).unwrap_or("")))
            .collect();
        let longest = uri_segments.iter().map(Vec::len).max().unwrap_or(0);
        let mut labels: Option<Vec<String>> = None;
        for depth in 2..=longest {
            let candidate: Vec<String> = uri_segments
                .iter()
                .map(|parts| {
                    let start = parts.len().saturating_sub(depth);
                    parts[start..].join(".")
                })
                .collect();
            let unique: std::collections::HashSet<&String> = candidate.iter().collect();
            if unique.len() == candidate.len() {
                labels = Some(candidate);
                break;
            }
        }
        match labels {
            Some(labels) => {
                for (entry, suffix) in group.into_iter().zip(labels) {
                    out.push((format!("{}:{}", label(&server), suffix), entry));
                }
            }
            None => {
                use sha2::Digest as _;
                for entry in group {
                    let uri = entry.get("uri").and_then(Value::as_str).unwrap_or("");
                    let hash = format!("{:x}", sha2::Sha256::digest(uri.as_bytes()));
                    let parts = segments(uri);
                    out.push((
                        format!("{}:{}.{}", label(&server), parts.join("."), &hash[..8]),
                        entry,
                    ));
                }
            }
        }
    }
    out
}

pub async fn catalog_entries(
    workspace: &Path,
    harness_root: &Path,
    allowed: Option<&[String]>,
) -> Vec<SkillEntry> {
    let allowed: Option<std::collections::HashSet<String>> = allowed.map(|names| {
        names
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });
    let mut roots = vec![
        workspace.join(".agents").join("skills"),
        harness_root.join(".agents").join("skills"),
        harness_root.join(".deep_agents").join("skills"),
    ];
    roots.sort();
    roots.dedup();
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in roots {
        let Ok(metadata) = tokio::fs::symlink_metadata(&root).await else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        let Ok(mut dir) = tokio::fs::read_dir(&root).await else {
            continue;
        };
        while let Ok(Some(entry)) = dir.next_entry().await {
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let path = entry.path();
            let skill_path = path.join("SKILL.md");
            let Some((name, description, _, sha256)) = read_skill(&skill_path).await else {
                continue;
            };
            if let Some(allowed) = &allowed
                && !allowed.contains(&name.to_ascii_lowercase())
            {
                continue;
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            entries.push(SkillEntry {
                name,
                description,
                source: root.to_string_lossy().replace('\\', "/"),
                sha256,
            });
        }
    }
    for (id, served) in mcp_virtual_skills() {
        let allowed_ok = allowed.as_ref().is_none_or(|set| {
            set.contains(&id.to_ascii_lowercase())
                || set.contains(
                    &served
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                )
        });
        if !allowed_ok || !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        entries.push(SkillEntry {
            description: served
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            source: format!(
                "mcp:{}",
                served.get("server").and_then(Value::as_str).unwrap_or("")
            ),
            sha256: served
                .pointer("/manifest/digest")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_start_matches("sha256:")
                .to_string(),
            name: id,
        });
    }
    for builtin in builtin_skills() {
        let allowed_ok = allowed.as_ref().is_none_or(|set| {
            set.contains(builtin.id) || set.contains(&builtin.name.to_ascii_lowercase())
        });
        if !allowed_ok || !seen.insert(builtin.id.to_string()) {
            continue;
        }
        use sha2::{Digest, Sha256};
        entries.push(SkillEntry {
            name: builtin.id.to_string(),
            description: builtin.description.to_string(),
            source: "builtin".to_string(),
            sha256: format!("{:x}", Sha256::digest(builtin.content.as_bytes())),
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}

/// Same catalog, filtered to an agent's configured skill names. `None` means
/// all discovered skills.
pub async fn catalog_block_for_agent(
    workspace: &Path,
    harness_root: &Path,
    allowed: Option<&[String]>,
) -> Option<String> {
    let entries = catalog_entries(workspace, harness_root, allowed).await;
    if entries.is_empty() {
        return None;
    }
    let mut text = String::from(
        "[SKILLS]\nLoad a skill with the skill tool before acting on a matching task.\n",
    );
    for entry in entries {
        text.push_str(&format!("- {}: {}\n", entry.name, entry.description));
    }
    Some(text)
}

/// One available skill as the upstream skill-guidance source renders it
/// (`vendor/opencode/packages/core/src/skill/instructions.ts`): id, name,
/// description. Stark skill names double as ids (the `skill` tool is called
/// by name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// Synchronous available-skill summaries for instruction selection: same
/// roots, allowlist, and dedupe as [`catalog_entries`], plus upstream's
/// `autoinvoke: false` exclusion, sorted by id.
pub fn skill_summaries(
    workspace: &Path,
    harness_root: &Path,
    allowed: Option<&[String]>,
) -> Vec<SkillSummary> {
    let allowed: Option<std::collections::HashSet<String>> = allowed.map(|names| {
        names
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });
    let mut roots = vec![
        workspace.join(".agents").join("skills"),
        harness_root.join(".agents").join("skills"),
        harness_root.join(".deep_agents").join("skills"),
    ];
    roots.sort();
    roots.dedup();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        let Ok(dir) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in dir.flatten() {
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            let skill_path = path.join("SKILL.md");
            if !is_real_file(&skill_path) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&skill_path) else {
                continue;
            };
            let fields = parse_frontmatter(&text);
            if fields
                .get("autoinvoke")
                .is_some_and(|value| value == "false")
            {
                continue;
            }
            let name = fields
                .get("name")
                .cloned()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().to_string())
                });
            let Some(name) = name else { continue };
            if let Some(allowed) = &allowed
                && !allowed.contains(&name.to_ascii_lowercase())
            {
                continue;
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let description = fields
                .get("description")
                .cloned()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback_description(&text));
            out.push(SkillSummary {
                id: name.clone(),
                name,
                description,
            });
        }
    }
    for (id, served) in mcp_virtual_skills() {
        let allowed_ok = allowed.as_ref().is_none_or(|set| {
            set.contains(&id.to_ascii_lowercase())
                || set.contains(
                    &served
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                )
        });
        if !allowed_ok || !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        out.push(SkillSummary {
            id: id.clone(),
            name: id,
            description: served
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    for builtin in builtin_skills() {
        let allowed_ok = allowed.as_ref().is_none_or(|set| {
            set.contains(builtin.id) || set.contains(&builtin.name.to_ascii_lowercase())
        });
        if allowed_ok && seen.insert(builtin.id.to_string()) {
            out.push(SkillSummary {
                id: builtin.id.to_string(),
                name: builtin.name.to_string(),
                description: builtin.description.to_string(),
            });
        }
    }
    out.sort_by(|left, right| left.id.cmp(&right.id));
    out
}

/// Loads an MCP virtual skill (`<server>:<name>` or the confirm-by-uri
/// address `<server>:<scheme://.../SKILL.md>`) with digest-verified
/// reads (upstream `opencode.mcp.skill` resolver + read paths).
async fn mcp_virtual_skill(ctx: &ToolContext, name: &str) -> ToolOutcome {
    if !stark_config::flags::enabled("mcp_skills") {
        return ToolOutcome::err(format!("Error: unknown skill '{name}'"));
    }
    let Some(manager) = crate::McpManager::global() else {
        return ToolOutcome::err(format!("Error: unknown skill '{name}'"));
    };
    // Address form: <server>:<uri ending /SKILL.md with a scheme>.
    let colon = name.find(':').unwrap_or(0);
    let rest = &name[colon + 1..];
    let is_address = colon > 0
        && rest.ends_with("/SKILL.md")
        && rest.split_once(':').is_some_and(|(scheme, after)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
                && scheme
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && !after.is_empty()
        });
    let (id, served) = if is_address {
        let server_label = &name[..colon];
        let server = server_label
            .replace("%2F", "/")
            .replace("%2f", "/")
            .replace("%5C", "\\");
        match manager.confirm_skill(&server, rest, ctx).await {
            Ok(served) => {
                let id = format!("{server_label}:{}", {
                    let uri = served.get("uri").and_then(Value::as_str).unwrap_or(rest);
                    let stripped = match uri.find("://") {
                        Some(index) => &uri[index + 3..],
                        None => uri,
                    };
                    stripped
                        .strip_suffix("/SKILL.md")
                        .unwrap_or(stripped)
                        .replace('/', ".")
                });
                (id, served)
            }
            Err(error) => {
                ctx.audit_event(
                    "skill_denied",
                    name,
                    serde_json::json!({"reason": "mcp_unconfirmed", "error": error}),
                );
                return ToolOutcome::err(format!(
                    "Error: MCP skill '{name}' was not confirmed by its server: {error}"
                ));
            }
        }
    } else {
        match mcp_virtual_skills()
            .into_iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(name))
        {
            Some((id, served)) => (id, served),
            None => {
                ctx.audit_event(
                    "skill_denied",
                    name,
                    serde_json::json!({"reason": "unknown"}),
                );
                return ToolOutcome::err(format!("Error: unknown skill '{name}'"));
            }
        }
    };
    let bare_name = served
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if let Some(allowed) = &ctx.allowed_skills
        && !allowed.contains(&id.to_ascii_lowercase())
        && !allowed.contains(&bare_name)
    {
        ctx.audit_event(
            "skill_denied",
            name,
            serde_json::json!({"reason": "allowlist"}),
        );
        return ToolOutcome::err(format!(
            "Error: skill '{name}' is not enabled for this agent"
        ));
    }
    let bytes = match manager.read_skill_file(&served, "SKILL.md", ctx).await {
        Ok(bytes) => bytes,
        Err(error) => {
            ctx.audit_event(
                "skill_denied",
                name,
                serde_json::json!({"reason": "mcp_read_failed", "error": error}),
            );
            return ToolOutcome::err(format!(
                "Error: MCP skill '{name}' could not be loaded: {error}"
            ));
        }
    };
    let text = String::from_utf8_lossy(&bytes).to_string();
    use sha2::{Digest, Sha256};
    let sha256 = format!("{:x}", Sha256::digest(text.as_bytes()));
    if let Some(hashes) = &ctx.allowed_skill_hashes {
        let expected = hashes
            .get(&id.to_ascii_lowercase())
            .or_else(|| hashes.get(&bare_name));
        if let Some(expected) = expected
            && expected != &sha256
        {
            ctx.audit_event(
                "skill_denied",
                name,
                serde_json::json!({"reason": "pin_mismatch", "expected": expected, "found": sha256}),
            );
            return ToolOutcome::err(format!(
                "Error: skill '{name}' changed (expected sha256 {expected}, found {sha256}); update the agent's skill_hashes"
            ));
        }
    }
    let body = skill_body(&text).to_string();
    let server_name = served.get("server").and_then(Value::as_str).unwrap_or("");
    ctx.audit_event(
        "skill_loaded",
        name,
        serde_json::json!({"sha256": sha256, "source": format!("mcp:{server_name}")}),
    );
    let uri = served.get("uri").and_then(Value::as_str).unwrap_or("");
    let files: Vec<PathBuf> = served
        .get("files")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|f| f.get("path").and_then(Value::as_str).map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default();
    ToolOutcome::ok(skill_model_output(&id, &body, Path::new(uri), &files))
}

pub async fn skill(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim) else {
        return ToolOutcome::err("Error: skill requires name");
    };
    if name.contains(':') {
        return mcp_virtual_skill(ctx, name).await;
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return ToolOutcome::err("Error: invalid skill name");
    }
    if let Some(allowed) = &ctx.allowed_skills
        && !allowed.contains(&name.to_ascii_lowercase())
    {
        tracing::debug!(skill = %name, "skill is not enabled for this agent");
        ctx.audit_event(
            "skill_denied",
            name,
            serde_json::json!({"reason": "allowlist"}),
        );
        return ToolOutcome::err(format!(
            "Error: skill '{name}' is not enabled for this agent"
        ));
    }
    for root in roots(ctx) {
        let Ok(metadata) = tokio::fs::symlink_metadata(&root).await else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        let skill_dir = root.join(name);
        let Ok(metadata) = tokio::fs::symlink_metadata(&skill_dir).await else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        let path = skill_dir.join("SKILL.md");
        let Some((_, _, text, sha256)) = read_skill(&path).await else {
            continue;
        };
        if let Some(hashes) = &ctx.allowed_skill_hashes
            && let Some(expected) = hashes.get(&name.to_ascii_lowercase())
            && expected != &sha256
        {
            tracing::warn!(
                skill = %name,
                expected = %expected,
                found = %sha256,
                "skill content does not match its pinned hash"
            );
            ctx.audit_event(
                "skill_denied",
                name,
                serde_json::json!({
                    "reason": "pin_mismatch",
                    "expected": expected,
                    "found": sha256,
                    "source": root.to_string_lossy().replace('\\', "/"),
                }),
            );
            return ToolOutcome::err(format!(
                "Error: skill '{name}' changed (expected sha256 {expected}, found {sha256}); update the agent's skill_hashes"
            ));
        }
        let body = skill_body(&text);
        ctx.audit_event(
            "skill_loaded",
            name,
            serde_json::json!({
                "sha256": sha256,
                "source": root.to_string_lossy().replace('\\', "/"),
            }),
        );
        let display_name = parse_frontmatter(&text)
            .get("name")
            .cloned()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| name.to_string());
        let files = skill_files(&skill_dir);
        return ToolOutcome::ok(skill_model_output(&display_name, body, &skill_dir, &files));
    }
    // Built-in skills resolve after disk roots (a same-named disk
    // skill shadows the builtin; upstream editor order agrees).
    if let Some(builtin) = builtin_skills()
        .into_iter()
        .find(|b| b.id.eq_ignore_ascii_case(name) || b.name.eq_ignore_ascii_case(name))
    {
        if let Some(allowed) = &ctx.allowed_skills
            && !allowed.contains(builtin.id)
            && !allowed.contains(&builtin.name.to_ascii_lowercase())
        {
            ctx.audit_event(
                "skill_denied",
                name,
                serde_json::json!({"reason": "allowlist"}),
            );
            return ToolOutcome::err(format!(
                "Error: skill '{name}' is not enabled for this agent"
            ));
        }
        use sha2::{Digest, Sha256};
        let sha256 = format!("{:x}", Sha256::digest(builtin.content.as_bytes()));
        if let Some(hashes) = &ctx.allowed_skill_hashes
            && let Some(expected) = hashes
                .get(builtin.id)
                .or_else(|| hashes.get(&builtin.name.to_ascii_lowercase()))
            && expected != &sha256
        {
            ctx.audit_event(
                "skill_denied",
                name,
                serde_json::json!({"reason": "pin_mismatch", "expected": expected, "found": sha256}),
            );
            return ToolOutcome::err(format!(
                "Error: skill '{name}' changed (expected sha256 {expected}, found {sha256}); update the agent's skill_hashes"
            ));
        }
        ctx.audit_event(
            "skill_loaded",
            name,
            serde_json::json!({"sha256": sha256, "source": "builtin"}),
        );
        let body = skill_body(&builtin.content).to_string();
        let directory = PathBuf::from(format!("skill://{}/SKILL.md", builtin.id));
        return ToolOutcome::ok(skill_model_output(
            builtin.name,
            &body,
            &directory,
            &builtin.files,
        ));
    }
    ctx.audit_event(
        "skill_denied",
        name,
        serde_json::json!({"reason": "unknown"}),
    );
    ToolOutcome::err(format!("Error: unknown skill '{name}'"))
}

/// A skill resolved for session invocation (upstream
/// `SessionSkill.get` + `Skill.instructions`): exact-ID lookup,
/// frontmatter-stripped body, MCP origin prefix.
pub struct ResolvedSkill {
    pub id: String,
    pub name: String,
    pub content: String,
}

pub enum SkillResolveError {
    NotFound,
    Load(String),
}

/// Resolves a skill for HTTP session invocation by exact ID
/// (upstream `Skill.ID`): disk directory name, builtin id, or MCP
/// `<server>:<name>` id. Unlike the model-facing `skill` tool this
/// applies no agent allowlist/pin gate and returns the raw body
/// (no `<skill_content>` wrapper).
pub async fn resolve_skill_invocation(
    ctx: &ToolContext,
    id: &str,
) -> Result<ResolvedSkill, SkillResolveError> {
    if id.contains(':') {
        return mcp_resolve_invocation(ctx, id).await;
    }
    for root in roots(ctx) {
        let Ok(metadata) = tokio::fs::symlink_metadata(&root).await else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        // Exact-ID lookup: compare directory entry names as strings
        // (path joins resolve case-insensitively on Windows).
        let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
            continue;
        };
        let mut skill_dir = None;
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name() == std::ffi::OsStr::new(id) {
                skill_dir = Some(entry.path());
                break;
            }
        }
        let Some(skill_dir) = skill_dir else {
            continue;
        };
        let Ok(metadata) = tokio::fs::symlink_metadata(&skill_dir).await else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        let path = skill_dir.join("SKILL.md");
        let Some((name, _, text, _)) = read_skill(&path).await else {
            continue;
        };
        return Ok(ResolvedSkill {
            id: id.to_string(),
            name,
            content: skill_body(&text).to_string(),
        });
    }
    if let Some(builtin) = builtin_skills().into_iter().find(|b| b.id == id) {
        return Ok(ResolvedSkill {
            id: builtin.id.to_string(),
            name: builtin.name.to_string(),
            content: skill_body(&builtin.content).to_string(),
        });
    }
    Err(SkillResolveError::NotFound)
}

async fn mcp_resolve_invocation(
    ctx: &ToolContext,
    name: &str,
) -> Result<ResolvedSkill, SkillResolveError> {
    if !stark_config::flags::enabled("mcp_skills") {
        return Err(SkillResolveError::NotFound);
    }
    let Some(manager) = crate::McpManager::global() else {
        return Err(SkillResolveError::NotFound);
    };
    let colon = name.find(':').unwrap_or(0);
    let rest = &name[colon + 1..];
    let is_address = colon > 0
        && rest.ends_with("/SKILL.md")
        && rest.split_once(':').is_some_and(|(scheme, after)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
                && scheme
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && !after.is_empty()
        });
    let (id, served) = if is_address {
        let server_label = &name[..colon];
        let server = server_label
            .replace("%2F", "/")
            .replace("%2f", "/")
            .replace("%5C", "\\");
        match manager.confirm_skill(&server, rest, ctx).await {
            Ok(served) => {
                let id = format!("{server_label}:{}", {
                    let uri = served.get("uri").and_then(Value::as_str).unwrap_or(rest);
                    let stripped = match uri.find("://") {
                        Some(index) => &uri[index + 3..],
                        None => uri,
                    };
                    stripped
                        .strip_suffix("/SKILL.md")
                        .unwrap_or(stripped)
                        .replace('/', ".")
                });
                (id, served)
            }
            Err(error) => return Err(SkillResolveError::Load(error)),
        }
    } else {
        match mcp_virtual_skills()
            .into_iter()
            .find(|(cid, _)| cid == name)
        {
            Some(pair) => pair,
            None => return Err(SkillResolveError::NotFound),
        }
    };
    let bytes = manager
        .read_skill_file(&served, "SKILL.md", ctx)
        .await
        .map_err(SkillResolveError::Load)?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    let body = skill_body(&text).to_string();
    let server_name = served.get("server").and_then(Value::as_str).unwrap_or("");
    let content = if server_name.is_empty() {
        body
    } else {
        format!(
            "This skill comes from MCP server \"{server_name}\", not from this machine.\n\n{body}"
        )
    };
    let skill_name = served
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.rsplit(':').next().unwrap_or(&id).to_string());
    Ok(ResolvedSkill {
        id,
        name: skill_name,
        content,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::QuestionBroker;

    fn context(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir, "v2-skill", Arc::new(QuestionBroker::new()))
    }

    #[tokio::test]
    async fn builtin_skills_catalog_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        // Summaries carry both builtins with upstream ids.
        let summaries = skill_summaries(dir.path(), dir.path(), None);
        let opencode = summaries
            .iter()
            .find(|s| s.id == "opencode")
            .expect("opencode builtin");
        assert_eq!(opencode.name, "OpenCode");
        assert!(opencode.description.contains("Stark itself"));
        assert!(summaries.iter().any(|s| s.id == "report"));

        // Catalog entries source builtin.
        let entries = catalog_entries(dir.path(), dir.path(), None).await;
        let agent_entry = entries
            .iter()
            .find(|e| e.name == "opencode")
            .expect("catalog opencode");
        assert_eq!(agent_entry.source, "builtin");

        // Loads render the skill wrapper with the Stark-local index.
        let outcome = skill(&ctx, &serde_json::json!({"name": "opencode"})).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("# Stark"), "{}", outcome.content);
        assert!(
            outcome.content.contains("check-rune.ps1"),
            "{}",
            outcome.content
        );
        assert!(
            !outcome.content.contains("opencode.ai/docs"),
            "{}",
            outcome.content
        );

        // Report carries the diagnostics snapshot.
        let outcome = skill(&ctx, &serde_json::json!({"name": "report"})).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("Runtime Diagnostics Snapshot"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("Stark_PersonalAgents"),
            "{}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn catalog_and_loader_read_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review code carefully.\n---\n\n# Review\n\nDo it.\n",
        )
        .unwrap();
        let ctx = context(dir.path());
        let catalog = catalog_block_for(dir.path(), dir.path()).await.unwrap();
        assert!(
            catalog.contains("review: Review code carefully."),
            "{catalog}"
        );
        let loaded = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(!loaded.is_error, "{}", loaded.content);
        assert!(loaded.content.contains("# Review"), "{}", loaded.content);
    }

    #[tokio::test]
    async fn skill_load_and_denial_emit_audit_events() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review.\n---\n# Review\n",
        )
        .unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let hook = Arc::new(move |kind: &str, subject: &str, detail: Value| {
            sink.lock()
                .unwrap()
                .push((kind.to_string(), subject.to_string(), detail));
        });
        let ctx = context(dir.path()).with_audit_hook(Some(hook));
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(!out.is_error, "{}", out.content);
        let out = skill(&ctx, &serde_json::json!({"name": "missing"})).await;
        assert!(out.is_error);
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|(kind, subject, _)| { kind == "skill_loaded" && subject == "review" })
        );
        assert!(
            events
                .iter()
                .any(|(kind, subject, _)| { kind == "skill_denied" && subject == "missing" })
        );
    }

    #[tokio::test]
    async fn pinned_skill_hash_blocks_changed_content() {
        use sha2::{Digest, Sha256};
        use std::collections::BTreeMap;

        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let path = skill_dir.join("SKILL.md");
        let original = "---\nname: review\ndescription: Review.\n---\n# Review\n";
        std::fs::write(&path, original).unwrap();
        let hash = format!("{:x}", Sha256::digest(original.as_bytes()));
        let mut pins = BTreeMap::new();
        pins.insert("review".to_string(), hash.clone());
        let ctx = context(dir.path()).with_allowed_skill_hashes(Some(pins));
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(!out.is_error, "{}", out.content);

        let entries = catalog_entries(dir.path(), dir.path(), None).await;
        let review = entries
            .iter()
            .find(|e| e.name == "review")
            .expect("review entry");
        assert_eq!(review.sha256, hash);
        assert!(review.source.ends_with(".agents/skills"));

        std::fs::write(
            &path,
            "---\nname: review\ndescription: Review.\n---\n# Changed\n",
        )
        .unwrap();
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("changed"), "{}", out.content);
    }

    #[tokio::test]
    async fn per_agent_skill_allowlist_blocks_others() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review code.\n---\n# Review\n",
        )
        .unwrap();
        let ctx = context(dir.path()).with_allowed_skills(Some(vec!["other".to_string()]));
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("not enabled"));
        let ctx = context(dir.path()).with_allowed_skills(Some(vec!["review".to_string()]));
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(!out.is_error, "{}", out.content);
    }

    #[tokio::test]
    async fn skill_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = skill(&ctx, &serde_json::json!({"name": "../secret"})).await;
        assert!(out.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_skill_entries_are_ignored() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("SKILL.md"),
            "---\nname: leaked\ndescription: Leaked.\n---\n# Leaked\n",
        )
        .unwrap();
        let skill_dir = dir.path().join(".agents/skills/leaked");
        std::fs::create_dir_all(&skill_dir).unwrap();
        symlink(outside.path().join("SKILL.md"), skill_dir.join("SKILL.md")).unwrap();
        symlink(outside.path(), dir.path().join(".agents/skills/linked-dir")).unwrap();

        let ctx = context(dir.path());
        let block = catalog_block_for(dir.path(), dir.path()).await;
        assert!(
            block.as_ref().is_none_or(|b| !b.contains("leaked")),
            "{block:?}"
        );
        let out = skill(&ctx, &serde_json::json!({"name": "leaked"})).await;
        assert!(out.is_error, "{}", out.content);
        let out = skill(&ctx, &serde_json::json!({"name": "linked-dir"})).await;
        assert!(out.is_error, "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_skill_root_is_ignored() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("review")).unwrap();
        std::fs::write(
            outside.path().join("review/SKILL.md"),
            "---\nname: review\ndescription: Outside.\n---\n# Outside\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        symlink(outside.path(), dir.path().join(".agents/skills")).unwrap();

        let ctx = context(dir.path());
        let block = catalog_block_for(dir.path(), dir.path()).await;
        assert!(
            block.as_ref().is_none_or(|b| !b.contains("review")),
            "{block:?}"
        );
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(out.is_error, "{}", out.content);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn junction_skill_root_is_ignored_on_windows() {
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("review")).unwrap();
        std::fs::write(
            outside.path().join("review/SKILL.md"),
            "---\nname: review\ndescription: Outside.\n---\n# Outside\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        let link = dir.path().join(".agents/skills");
        // Junctions do not need Developer Mode, so this covers the common
        // Windows reparse-point bypass even when symlink creation is denied.
        let script = format!(
            "New-Item -ItemType Junction -Path '{}' -Target '{}' | Out-Null",
            link.display(),
            outside.path().display()
        );
        let created = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !created {
            return;
        }

        let ctx = context(dir.path());
        let block = catalog_block_for(dir.path(), dir.path()).await;
        assert!(
            block.as_ref().is_none_or(|b| !b.contains("review")),
            "{block:?}"
        );
        let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
        assert!(out.is_error, "{}", out.content);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn symlinked_skill_files_are_ignored_on_windows() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("SKILL.md"),
            "---\nname: leaked\ndescription: Leaked.\n---\n# Leaked\n",
        )
        .unwrap();
        let skill_dir = dir.path().join(".agents/skills/leaked");
        std::fs::create_dir_all(&skill_dir).unwrap();
        // Creating symlinks needs Developer Mode or elevation; skip otherwise.
        if symlink_file(outside.path().join("SKILL.md"), skill_dir.join("SKILL.md")).is_err() {
            return;
        }
        let _ = symlink_dir(outside.path(), dir.path().join(".agents/skills/linked-dir"));

        let ctx = context(dir.path());
        let block = catalog_block_for(dir.path(), dir.path()).await;
        assert!(
            block.as_ref().is_none_or(|b| !b.contains("leaked")),
            "{block:?}"
        );
        let out = skill(&ctx, &serde_json::json!({"name": "leaked"})).await;
        assert!(out.is_error, "{}", out.content);
        let out = skill(&ctx, &serde_json::json!({"name": "linked-dir"})).await;
        assert!(out.is_error, "{}", out.content);

        let root_workspace = tempfile::tempdir().unwrap();
        let root_outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root_outside.path().join("review")).unwrap();
        std::fs::write(
            root_outside.path().join("review/SKILL.md"),
            "---\nname: review\ndescription: Outside.\n---\n# Outside\n",
        )
        .unwrap();
        std::fs::create_dir_all(root_workspace.path().join(".agents")).unwrap();
        if symlink_dir(
            root_outside.path(),
            root_workspace.path().join(".agents/skills"),
        )
        .is_ok()
        {
            let ctx = context(root_workspace.path());
            let block = catalog_block_for(root_workspace.path(), root_workspace.path()).await;
            assert!(
                block.as_ref().is_none_or(|b| !b.contains("review")),
                "{block:?}"
            );
            let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
            assert!(out.is_error, "{}", out.content);
        }
    }
}
