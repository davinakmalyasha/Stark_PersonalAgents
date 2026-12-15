//! Layered JSONC config documents — a trimmed port of upstream
//! `packages/core/src/config.ts` discovery (MIT, OpenCode authors).
//!
//! Layers, lowest to highest priority (upstream order without the
//! managed-policy, integration, well-known, direct-file, and overlay
//! layers): harness global document, `OPENCODE_CONFIG` explicit file,
//! project documents (ancestor walk far-to-near; per directory
//! `.opencode/opencode.json`, `.opencode/opencode.jsonc`,
//! `opencode.json`, `opencode.jsonc`), and the
//! `OPENCODE_CONFIG_CONTENT` inline document. Each document goes through
//! `{file:path}` then `{env:VAR}` substitution like upstream
//! `config/variable.ts` (escaped-value retry when the raw substitution
//! breaks JSON), then JSONC parsing (comments + trailing commas).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/config/discovery.ts):
//! system/managed-preferences/registry layers, `.claude`/`.agents`
//! config dirs, well-known integration documents, and the
//! `project_overlay` layer are not read. Unparseable or non-object
//! documents are skipped instead of failing the load. There is no
//! watcher subscription: documents are re-read on each load, and the
//! flags global is refreshed at config-store open/reload.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// One loaded config document, in priority order (lowest first).
#[derive(Debug, Clone)]
pub struct ConfigEntry {
    /// Display source: the file path, or `OPENCODE_CONFIG_CONTENT`.
    pub source: String,
    pub value: Value,
}

pub(crate) fn global_candidates(harness_root: &Path) -> Vec<PathBuf> {
    let dir = harness_root.join(".deep_agents").join("config");
    vec![dir.join("opencode.json"), dir.join("opencode.jsonc")]
}

fn project_dirs(workspace: &Path, harness_root: &Path) -> Vec<PathBuf> {
    // Ancestor walk far-to-near, bounded by the nearest `.git` root
    // (inclusive) or by the harness root when the workspace sits under
    // it; otherwise just the workspace directory itself.
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut current: Option<&Path> = Some(workspace);
    while let Some(dir) = current {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() || same_path(dir, harness_root) {
            break;
        }
        current = dir.parent();
    }
    if !dirs.iter().any(|dir| same_path(dir, harness_root)) && !workspace.starts_with(harness_root)
    {
        // Outside the harness: only the workspace directory (its own
        // ancestors belong to other projects/tooling).
        dirs.retain(|dir| same_path(dir, workspace));
    }
    dirs.reverse();
    dirs
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize().ok(), right.canonicalize().ok()) {
        (Some(a), Some(b)) => a == b,
        _ => left == right,
    }
}

fn project_candidates(dir: &Path) -> Vec<PathBuf> {
    vec![
        dir.join(".opencode").join("opencode.json"),
        dir.join(".opencode").join("opencode.jsonc"),
        dir.join("opencode.json"),
        dir.join("opencode.jsonc"),
    ]
}

fn read_document(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_document(&text, path.parent().unwrap_or(path))
}

fn parse_document(text: &str, config_dir: &Path) -> Option<Value> {
    let with_files = substitute_files(text, config_dir);
    let raw = substitute_env(&with_files, false);
    if let Some(value) = parse_jsonc(&raw) {
        return Some(value);
    }
    let escaped = substitute_env(&with_files, true);
    parse_jsonc(&escaped)
}

fn parse_jsonc(text: &str) -> Option<Value> {
    let stripped = strip_jsonc(text);
    let value: Value = serde_json::from_str(&stripped).ok()?;
    value.is_object().then_some(value)
}

/// Strips `//` and `/* */` comments and trailing commas, string-aware.
fn strip_jsonc(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                out.push(bytes[index + 1]);
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                out.push(byte);
                index += 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    if bytes[index] == b'\n' {
                        out.push(b'\n');
                    }
                    index += 1;
                }
                index += 2;
            }
            b',' => {
                // Trailing comma: dropped when the next non-space token
                // closes an object or array.
                let mut lookahead = index + 1;
                while lookahead < bytes.len() && bytes[lookahead].is_ascii_whitespace() {
                    lookahead += 1;
                }
                if !matches!(bytes.get(lookahead), Some(b'}') | Some(b']')) {
                    out.push(byte);
                }
                index += 1;
            }
            _ => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn substitute_env(text: &str, escape: bool) -> String {
    if !text.contains("{env:") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "{env:".len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let value = std::env::var(name).unwrap_or_default();
        if escape {
            let encoded = serde_json::to_string(&value).unwrap_or_default();
            out.push_str(&encoded[1..encoded.len().saturating_sub(1)]);
        } else {
            out.push_str(&value);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn substitute_files(text: &str, config_dir: &Path) -> String {
    if !text.contains("{file:") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{file:") {
        // Skip tokens inside a `//` comment line (upstream behavior).
        let line_start = rest[..start].rfind('\n').map(|at| at + 1).unwrap_or(0);
        if rest[line_start..start].trim_start().starts_with("//") {
            out.push_str(&rest[..start + "{file:".len()]);
            rest = &rest[start + "{file:".len()..];
            continue;
        }
        let after = &rest[start + "{file:".len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        out.push_str(&rest[..start]);
        let raw_path = &after[..end];
        let expanded = expand_home(raw_path);
        let resolved = if Path::new(&expanded).is_absolute() {
            PathBuf::from(expanded)
        } else {
            config_dir.join(expanded)
        };
        // Like a missing {env:VAR}, a missing file substitutes empty so
        // one stale secret reference cannot take down every load.
        let content = std::fs::read_to_string(&resolved)
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        let encoded = serde_json::to_string(&content).unwrap_or_default();
        out.push_str(&encoded[1..encoded.len().saturating_sub(1)]);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_home(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    raw.to_string()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

/// Loads every config document for a workspace, lowest priority first:
/// harness global, `OPENCODE_CONFIG` explicit file, project ancestors,
/// `OPENCODE_CONFIG_CONTENT` inline.
pub fn load_documents(harness_root: &Path, workspace: Option<&Path>) -> Vec<ConfigEntry> {
    let mut entries: Vec<ConfigEntry> = Vec::new();
    for path in global_candidates(harness_root) {
        if let Some(value) = read_document(&path) {
            entries.push(ConfigEntry {
                source: path.display().to_string(),
                value,
            });
        }
    }
    // Integration documents (Console remote config), loaded right
    // after the global layer like upstream (config loads them after
    // managed policies; Stark has no managed layer).
    for document in crate::flags::global_integration() {
        entries.push(ConfigEntry {
            source: "integration:opencode".to_string(),
            value: document,
        });
    }
    if let Ok(explicit) = std::env::var("OPENCODE_CONFIG")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(&explicit);
        if let Some(value) = read_document(&path) {
            entries.push(ConfigEntry {
                source: path.display().to_string(),
                value,
            });
        }
    }
    if let Some(workspace) = workspace {
        for dir in project_dirs(workspace, harness_root) {
            for path in project_candidates(&dir) {
                if let Some(value) = read_document(&path) {
                    entries.push(ConfigEntry {
                        source: path.display().to_string(),
                        value,
                    });
                }
            }
        }
    }
    if let Ok(content) = std::env::var("OPENCODE_CONFIG_CONTENT")
        && !content.is_empty()
    {
        let base = workspace.unwrap_or(harness_root);
        if let Some(value) = parse_document(&content, base) {
            entries.push(ConfigEntry {
                source: "OPENCODE_CONFIG_CONTENT".to_string(),
                value,
            });
        }
    }
    entries
}

/// Deep-merges documents lowest-to-highest: objects merge recursively,
/// scalars and arrays replace.
pub fn merged(entries: &[ConfigEntry]) -> Value {
    let mut out = Value::Object(Map::new());
    for entry in entries {
        merge_into(&mut out, &entry.value);
    }
    out
}

fn merge_into(target: &mut Value, source: &Value) {
    if matches!(target, Value::Object(_)) && matches!(source, Value::Object(_)) {
        let Value::Object(target_map) = target else {
            unreachable!()
        };
        let Value::Object(source_map) = source else {
            unreachable!()
        };
        for (key, incoming) in source_map {
            match target_map.get_mut(key) {
                Some(existing) => merge_into(existing, incoming),
                None => {
                    target_map.insert(key.clone(), incoming.clone());
                }
            }
        }
        return;
    }
    *target = source.clone();
}

/// The `experimental.*` flag layer (upstream flag resolver): the whole
/// `experimental` object of the highest-priority document that sets
/// one, as boolean entries — except `all_flags`, which upstream
/// resolves independently from the highest-priority document that
/// sets it, so a global switch survives a higher document's own
/// `experimental` block (flag/resolve.ts).
/// Reads `experimental.<key>.model` from the highest-priority
/// document that sets it (upstream `experimental.<kind>_generate`
/// accepts `bool | { model }`; only the object form is retained
/// here — the bool form stays in flag resolution).
pub fn experimental_model(entries: &[ConfigEntry], key: &str) -> Option<String> {
    entries.iter().rev().find_map(|entry| {
        entry
            .value
            .get("experimental")
            .and_then(|experimental| experimental.get(key))
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

/// Reads `experimental.<key>` as an integer from the
/// highest-priority document that sets it (upstream
/// `Config.latest(entries, "experimental")?.<key>`; used for
/// `subagent_depth`).
pub fn experimental_i64(entries: &[ConfigEntry], key: &str) -> Option<i64> {
    entries.iter().rev().find_map(|entry| {
        let value = entry
            .value
            .get("experimental")
            .and_then(|experimental| experimental.get(key))?;
        value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
    })
}

pub fn experimental_flags(entries: &[ConfigEntry]) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    if let Some(entry) = entries.iter().rev().find(|entry| {
        entry
            .value
            .get("experimental")
            .is_some_and(Value::is_object)
    }) && let Some(object) = entry.value.get("experimental").and_then(Value::as_object)
    {
        for (key, value) in object {
            if let Some(flag) = value.as_bool() {
                out.insert(key.clone(), flag);
            }
        }
    }
    // `all_flags` is looked up independently (upstream
    // `findLast(... all_flags !== undefined)`): the highest document
    // that sets it wins even when a higher document's `experimental`
    // block says nothing about it. A non-boolean value counts as set
    // (and not `true`), clearing any lower boolean.
    out.remove("all_flags");
    if let Some(entry) = entries.iter().rev().find(|entry| {
        entry
            .value
            .get("experimental")
            .and_then(|experimental| experimental.get("all_flags"))
            .is_some()
    }) && let Some(flag) = entry
        .value
        .get("experimental")
        .and_then(|experimental| experimental.get("all_flags"))
        .and_then(Value::as_bool)
    {
        out.insert("all_flags".to_string(), flag);
    }
    out
}

/// Refreshes the process-global flags `experimental` layer from the
/// harness-global documents (global + explicit + inline; the project
/// layer is per-workspace and feeds instruction selection, not the
/// process flags). Called at config-store open/reload.
pub fn refresh_global(harness_root: &Path) {
    let entries = load_documents(harness_root, None);
    crate::flags::set_global_experimental(experimental_flags(&entries));
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn jsonc_comments_and_trailing_commas_parse() {
        let text = r#"{
          // a comment
          "a": 1, /* block
          comment */ "b": [1, 2,],
          "url": "https://example.com // not a comment",
        }"#;
        let value = parse_jsonc(text).expect("jsonc");
        assert_eq!(value["a"], json!(1));
        assert_eq!(value["b"], json!([1, 2]));
        assert_eq!(value["url"], json!("https://example.com // not a comment"));
    }

    #[test]
    fn env_substitution_raw_then_escaped() {
        // SAFETY: unique var name read only by this test.
        unsafe { std::env::set_var("STARK_TEST_CFG_QUOTED", "a\"b\\c") };
        let text = "{\"v\": \"{env:STARK_TEST_CFG_QUOTED}\"}";
        let raw = substitute_env(text, false);
        assert!(parse_jsonc(&raw).is_none());
        let escaped = substitute_env(text, true);
        assert_eq!(parse_jsonc(&escaped).unwrap()["v"], json!("a\"b\\c"));
        // SAFETY: same unique var.
        unsafe { std::env::remove_var("STARK_TEST_CFG_QUOTED") };
    }

    #[test]
    fn file_substitution_reads_relative_and_missing_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "  s3cr3t\n").unwrap();
        let text = "{\"a\": \"{file:secret.txt}\", \"b\": \"{file:missing.txt}\"}";
        let value = parse_document(text, dir.path()).expect("doc");
        assert_eq!(value["a"], json!("s3cr3t"));
        assert_eq!(value["b"], json!(""));
    }

    #[test]
    fn layered_load_merges_and_experimental_takes_highest_document() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join("harness");
        let config_dir = harness.join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("opencode.jsonc"),
            r#"{"experimental": {"artifacts": true, "all_flags": true}, "theme": {"bg": "black", "fg": "white"}}"#,
        )
        .unwrap();
        let workspace = harness.join("proj");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("opencode.jsonc"),
            r#"{"experimental": {"media_blob": false}, "theme": {"fg": "red"}}"#,
        )
        .unwrap();

        let entries = load_documents(&harness, Some(&workspace));
        assert_eq!(entries.len(), 2);
        let merged = merged(&entries);
        assert_eq!(merged["theme"]["bg"], json!("black"));
        assert_eq!(merged["theme"]["fg"], json!("red"));

        // Highest document that sets `experimental` wins as a whole
        // (upstream flag resolver), but `all_flags` is resolved
        // independently: the global switch survives the project
        // layer's own block.
        let flags = experimental_flags(&entries);
        assert_eq!(flags.get("media_blob"), Some(&false));
        assert_eq!(flags.get("artifacts"), None);
        assert_eq!(flags.get("all_flags"), Some(&true));
    }

    #[test]
    fn all_flags_highest_defining_document_wins() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join("harness");
        let config_dir = harness.join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("opencode.jsonc"),
            r#"{"experimental": {"all_flags": true}}"#,
        )
        .unwrap();
        let workspace = harness.join("proj");
        std::fs::create_dir_all(&workspace).unwrap();
        // Higher document sets all_flags false: independent lookup
        // picks it (false falls through in flag resolution).
        std::fs::write(
            workspace.join("opencode.jsonc"),
            r#"{"experimental": {"all_flags": false, "media_blob": true}}"#,
        )
        .unwrap();
        let entries = load_documents(&harness, Some(&workspace));
        let flags = experimental_flags(&entries);
        assert_eq!(flags.get("all_flags"), Some(&false));
        assert_eq!(flags.get("media_blob"), Some(&true));

        // A non-boolean all_flags counts as set (upstream `!== undefined`)
        // and suppresses the lower document's true.
        std::fs::write(
            workspace.join("opencode.jsonc"),
            r#"{"experimental": {"all_flags": "yes", "media_blob": true}}"#,
        )
        .unwrap();
        let entries = load_documents(&harness, Some(&workspace));
        let flags = experimental_flags(&entries);
        assert_eq!(flags.get("all_flags"), None);
        assert_eq!(flags.get("media_blob"), Some(&true));
    }

    #[test]
    fn project_ancestors_far_to_near_and_git_bound() {
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join("harness");
        let nested = harness.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(harness.join("a").join(".git")).unwrap();
        std::fs::write(harness.join("opencode.jsonc"), "{}").unwrap();
        std::fs::write(harness.join("a").join("opencode.jsonc"), r#"{"x": 1}"#).unwrap();
        std::fs::write(nested.join("opencode.jsonc"), r#"{"x": 2}"#).unwrap();

        let entries = load_documents(&harness, Some(&nested));
        let xs: Vec<i64> = entries
            .iter()
            .filter_map(|entry| entry.value.get("x").and_then(Value::as_i64))
            .collect();
        // Far (a/) loads before near (a/b/); the harness-root document
        // above the .git bound is not collected as a project layer.
        assert_eq!(xs, vec![1, 2]);
    }
}
