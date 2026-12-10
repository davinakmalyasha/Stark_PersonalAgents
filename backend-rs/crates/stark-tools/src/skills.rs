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
    names.into_iter().collect()
}

pub async fn catalog_block_for(workspace: &Path, harness_root: &Path) -> Option<String> {
    catalog_block_for_agent(workspace, harness_root, None).await
}

/// Discovered skills with the source root and content hash. Used by preview
/// and audit; the prompt catalog only needs name/description.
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
    out.sort_by(|left, right| left.id.cmp(&right.id));
    out
}

pub async fn skill(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim) else {
        return ToolOutcome::err("Error: skill requires name");
    };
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
    ctx.audit_event(
        "skill_denied",
        name,
        serde_json::json!({"reason": "unknown"}),
    );
    ToolOutcome::err(format!("Error: unknown skill '{name}'"))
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
        assert_eq!(entries[0].sha256, hash);
        assert!(entries[0].source.ends_with(".agents/skills"));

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
        assert!(catalog_block_for(dir.path(), dir.path()).await.is_none());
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
        assert!(catalog_block_for(dir.path(), dir.path()).await.is_none());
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
        assert!(catalog_block_for(dir.path(), dir.path()).await.is_none());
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
        assert!(catalog_block_for(dir.path(), dir.path()).await.is_none());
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
            assert!(
                catalog_block_for(root_workspace.path(), root_workspace.path())
                    .await
                    .is_none()
            );
            let out = skill(&ctx, &serde_json::json!({"name": "review"})).await;
            assert!(out.is_error, "{}", out.content);
        }
    }
}
