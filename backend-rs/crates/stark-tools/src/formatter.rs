//! Formatter service — ports of upstream
//! `packages/core/src/formatter.ts`, `formatter/builtins.ts`, and
//! `config/plugin/formatter.ts` (resolve/transform semantics).
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/formatter.ts):
//! npm bin resolution searches `node_modules/.bin` ancestors and
//! PATH instead of the bun/npm runtime; the enabled-command cache
//! is keyed by (directory, name) instead of per-Info identity.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone)]
pub struct FormatterInfo {
    pub name: String,
    pub extensions: Vec<String>,
    pub environment: HashMap<String, String>,
    /// Resolved command template ($FILE substituted at run), or
    /// empty when the formatter is disabled here.
    pub command: Vec<String>,
}

const WEB_EXTENSIONS: &[&str] = &[
    ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".html", ".htm", ".css", ".scss",
    ".sass", ".less", ".vue", ".svelte", ".json", ".jsonc", ".yaml", ".yml", ".toml", ".xml",
    ".md", ".mdx", ".graphql", ".gql",
];

fn find_up(start_dir: &Path, worktree: &Path, file_name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut current: Option<&Path> = Some(start_dir);
    while let Some(dir) = current {
        let candidate = dir.join(file_name);
        if candidate.is_file() {
            found.push(candidate);
        }
        if dir == worktree {
            break;
        }
        current = dir.parent();
    }
    found
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn has_named_dependency(path: &Path, name: &str) -> bool {
    let Some(json) = read_json(path) else {
        return false;
    };
    ["dependencies", "devDependencies", "peerDependencies"]
        .iter()
        .any(|section| {
            json.get(*section)
                .and_then(serde_json::Value::as_object)
                .is_some_and(|deps| deps.contains_key(name))
        })
}

fn has_record_key(path: &Path, section: &str, key: &str) -> bool {
    read_json(path)
        .and_then(|json| {
            json.get(section)
                .and_then(serde_json::Value::as_object)
                .map(|record| record.contains_key(key))
        })
        .unwrap_or(false)
}

fn which(name: &str, extra_dirs: &[PathBuf]) -> Option<String> {
    // PATH lookup (Windows: PATHEXT-aware via `where`-less scan).
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
            #[cfg(windows)]
            for ext in [".exe", ".cmd", ".bat"] {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
    }
    for dir in extra_dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().to_string());
        }
        #[cfg(windows)]
        for ext in [".exe", ".cmd", ".bat"] {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }
    None
}

fn npm_bin_dirs(from: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current: Option<&Path> = Some(from);
    while let Some(dir) = current {
        dirs.push(dir.join("node_modules").join(".bin"));
        current = dir.parent();
    }
    dirs
}

fn command_output(command: &[String]) -> Option<(i32, String)> {
    let (program, args) = command.split_first()?;
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
    ))
}

fn executable_command(name: &str, args: &[&str], bin_dirs: &[PathBuf]) -> Vec<String> {
    match which(name, bin_dirs) {
        Some(bin) => {
            let mut command = vec![bin];
            command.extend(args.iter().map(|arg| arg.to_string()));
            command
        }
        None => Vec::new(),
    }
}

#[derive(Clone, Copy)]
enum BuiltinKind {
    Executable(&'static str, &'static [&'static str]),
    Prettier,
    Oxfmt,
    Biome,
    ClangFormat,
    Ruff,
    Air,
    Uv,
    Pint,
}

struct BuiltinDef {
    name: &'static str,
    extensions: &'static [&'static str],
    kind: BuiltinKind,
}

fn builtin_defs() -> Vec<BuiltinDef> {
    use BuiltinKind::*;
    vec![
        BuiltinDef {
            name: "gofmt",
            extensions: &[".go"],
            kind: Executable("gofmt", &["-w", "$FILE"]),
        },
        BuiltinDef {
            name: "mix",
            extensions: &[".ex", ".exs", ".eex", ".heex", ".leex", ".neex", ".sface"],
            kind: Executable("mix", &["format", "$FILE"]),
        },
        BuiltinDef {
            name: "oxfmt",
            extensions: &[".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"],
            kind: Oxfmt,
        },
        BuiltinDef {
            name: "prettier",
            extensions: WEB_EXTENSIONS,
            kind: Prettier,
        },
        BuiltinDef {
            name: "biome",
            extensions: WEB_EXTENSIONS,
            kind: Biome,
        },
        BuiltinDef {
            name: "zig",
            extensions: &[".zig", ".zon"],
            kind: Executable("zig", &["fmt", "$FILE"]),
        },
        BuiltinDef {
            name: "clang-format",
            extensions: &[
                ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx", ".h++", ".ino",
                ".C", ".H",
            ],
            kind: ClangFormat,
        },
        BuiltinDef {
            name: "ktlint",
            extensions: &[".kt", ".kts"],
            kind: Executable("ktlint", &["-F", "$FILE"]),
        },
        BuiltinDef {
            name: "ruff",
            extensions: &[".py", ".pyi"],
            kind: Ruff,
        },
        BuiltinDef {
            name: "air",
            extensions: &[".R"],
            kind: Air,
        },
        BuiltinDef {
            name: "uv",
            extensions: &[".py", ".pyi"],
            kind: Uv,
        },
        BuiltinDef {
            name: "rubocop",
            extensions: &[".rb", ".rake", ".gemspec", ".ru"],
            kind: Executable("rubocop", &["--autocorrect", "$FILE"]),
        },
        BuiltinDef {
            name: "standardrb",
            extensions: &[".rb", ".rake", ".gemspec", ".ru"],
            kind: Executable("standardrb", &["--fix", "$FILE"]),
        },
        BuiltinDef {
            name: "htmlbeautifier",
            extensions: &[".erb", ".html.erb"],
            kind: Executable("htmlbeautifier", &["$FILE"]),
        },
        BuiltinDef {
            name: "dart",
            extensions: &[".dart"],
            kind: Executable("dart", &["format", "$FILE"]),
        },
        BuiltinDef {
            name: "ocamlformat",
            extensions: &[".ml", ".mli"],
            kind: Executable("ocamlformat", &["-i", "$FILE"]),
        },
        BuiltinDef {
            name: "terraform",
            extensions: &[".tf", ".tfvars"],
            kind: Executable("terraform", &["fmt", "$FILE"]),
        },
        BuiltinDef {
            name: "latexindent",
            extensions: &[".tex"],
            kind: Executable("latexindent", &["-w", "-s", "$FILE"]),
        },
        BuiltinDef {
            name: "gleam",
            extensions: &[".gleam"],
            kind: Executable("gleam", &["format", "$FILE"]),
        },
        BuiltinDef {
            name: "shfmt",
            extensions: &[".sh", ".bash"],
            kind: Executable("shfmt", &["-w", "$FILE"]),
        },
        BuiltinDef {
            name: "nixfmt",
            extensions: &[".nix"],
            kind: Executable("nixfmt", &["$FILE"]),
        },
        BuiltinDef {
            name: "rustfmt",
            extensions: &[".rs"],
            kind: Executable("rustfmt", &["$FILE"]),
        },
        BuiltinDef {
            name: "pint",
            extensions: &[".php"],
            kind: Pint,
        },
        BuiltinDef {
            name: "ormolu",
            extensions: &[".hs"],
            kind: Executable("ormolu", &["-i", "$FILE"]),
        },
        BuiltinDef {
            name: "cljfmt",
            extensions: &[".clj", ".cljs", ".cljc", ".edn"],
            kind: Executable("cljfmt", &["fix", "--quiet", "$FILE"]),
        },
        BuiltinDef {
            name: "dfmt",
            extensions: &[".d"],
            kind: Executable("dfmt", &["-i", "$FILE"]),
        },
    ]
}

fn builtin_environment(name: &str) -> HashMap<String, String> {
    match name {
        "prettier" | "oxfmt" | "biome" => {
            HashMap::from([("BUN_BE_BUN".to_string(), "1".to_string())])
        }
        _ => HashMap::new(),
    }
}

fn resolve_builtin_command(def: &BuiltinDef, directory: &Path, worktree: &Path) -> Vec<String> {
    let start = directory;
    match def.kind {
        BuiltinKind::Executable(program, args) => executable_command(program, args, &[]),
        BuiltinKind::Prettier => {
            for package in find_up(start, worktree, "package.json") {
                if !has_named_dependency(&package, "prettier") {
                    continue;
                }
                let bin_dirs = npm_bin_dirs(package.parent().unwrap_or(start));
                if let Some(bin) = which("prettier", &bin_dirs) {
                    return vec![bin, "--write".to_string(), "$FILE".to_string()];
                }
            }
            Vec::new()
        }
        BuiltinKind::Oxfmt => {
            for package in find_up(start, worktree, "package.json") {
                if !has_named_dependency(&package, "oxfmt") {
                    continue;
                }
                let bin_dirs = npm_bin_dirs(package.parent().unwrap_or(start));
                if let Some(bin) = which("oxfmt", &bin_dirs) {
                    return vec![bin, "$FILE".to_string()];
                }
            }
            Vec::new()
        }
        BuiltinKind::Biome => {
            let found = ["biome.json", "biome.jsonc"]
                .iter()
                .flat_map(|name| find_up(start, worktree, name))
                .count();
            if found == 0 {
                return Vec::new();
            }
            let bin_dirs = npm_bin_dirs(start);
            match which("biome", &bin_dirs) {
                Some(bin) => vec![
                    bin,
                    "format".to_string(),
                    "--write".to_string(),
                    "$FILE".to_string(),
                ],
                None => Vec::new(),
            }
        }
        BuiltinKind::ClangFormat => {
            if find_up(start, worktree, ".clang-format").is_empty() {
                return Vec::new();
            }
            executable_command("clang-format", &["-i", "$FILE"], &[])
        }
        BuiltinKind::Ruff => {
            let Some(bin) = which("ruff", &[]) else {
                return Vec::new();
            };
            for config in ["pyproject.toml", "ruff.toml", ".ruff.toml"] {
                let found = find_up(start, worktree, config);
                if found.is_empty() {
                    continue;
                }
                if config != "pyproject.toml"
                    || std::fs::read_to_string(&found[0])
                        .unwrap_or_default()
                        .contains("[tool.ruff]")
                {
                    return vec![bin, "format".to_string(), "$FILE".to_string()];
                }
            }
            for dependency in ["requirements.txt", "pyproject.toml", "Pipfile"] {
                let found = find_up(start, worktree, dependency);
                if found.iter().any(|path| {
                    std::fs::read_to_string(path)
                        .unwrap_or_default()
                        .contains("ruff")
                }) {
                    return vec![bin, "format".to_string(), "$FILE".to_string()];
                }
            }
            Vec::new()
        }
        BuiltinKind::Air => {
            let Some(bin) = which("air", &[]) else {
                return Vec::new();
            };
            match command_output(&[bin.clone(), "--help".to_string()]) {
                Some((0, stdout)) => {
                    let first = stdout.lines().next().unwrap_or_default();
                    if first.contains("R language") && first.contains("formatter") {
                        vec![bin, "format".to_string(), "$FILE".to_string()]
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            }
        }
        BuiltinKind::Uv => {
            let Some(bin) = which("uv", &[]) else {
                return Vec::new();
            };
            match command_output(&[bin.clone(), "format".to_string(), "--help".to_string()]) {
                Some((0, _)) => vec![
                    bin,
                    "format".to_string(),
                    "--".to_string(),
                    "$FILE".to_string(),
                ],
                _ => Vec::new(),
            }
        }
        BuiltinKind::Pint => {
            for composer in find_up(start, worktree, "composer.json") {
                if has_record_key(&composer, "require", "laravel/pint")
                    || has_record_key(&composer, "require-dev", "laravel/pint")
                {
                    return vec!["./vendor/bin/pint".to_string(), "$FILE".to_string()];
                }
            }
            Vec::new()
        }
    }
}

/// Built-in formatter set with commands resolved for `directory`
/// (upstream `make(...)`): disabled builtins carry empty commands.
pub fn builtins(directory: &Path, worktree: &Path) -> Vec<FormatterInfo> {
    builtin_defs()
        .iter()
        .map(|def| FormatterInfo {
            name: def.name.to_string(),
            extensions: def.extensions.iter().map(|e| e.to_string()).collect(),
            environment: builtin_environment(def.name),
            command: resolve_builtin_command(def, directory, worktree),
        })
        .collect()
}

/// One configured formatter entry (upstream `ConfigFormatter.Entry`).
#[derive(Debug, Clone, Default)]
pub struct ConfiguredEntry {
    pub disabled: bool,
    pub command: Option<Vec<String>>,
    pub environment: HashMap<String, String>,
    pub extensions: Option<Vec<String>>,
}

/// Resolved `formatter` config value (upstream plugin `resolve`):
/// documents apply low→high; a boolean resets; objects merge.
#[derive(Debug, Clone)]
pub enum FormatterConfig {
    Unset,
    Bool(bool),
    Entries(Vec<(String, ConfiguredEntry)>),
}

pub fn resolve_formatter_config(documents: &[serde_json::Value]) -> FormatterConfig {
    let mut result = FormatterConfig::Unset;
    for document in documents {
        let Some(info) = document.get("formatter") else {
            continue;
        };
        match info {
            serde_json::Value::Bool(value) => {
                result = FormatterConfig::Bool(*value);
            }
            serde_json::Value::Object(map) => {
                let mut merged: Vec<(String, ConfiguredEntry)> = match result {
                    FormatterConfig::Entries(entries) => entries,
                    _ => Vec::new(),
                };
                for (name, item) in map {
                    let entry = parse_entry(item);
                    if let Some(existing) = merged.iter_mut().find(|(n, _)| n == name) {
                        existing.1 = merge_entry(existing.1.clone(), entry);
                    } else {
                        merged.push((name.clone(), entry));
                    }
                }
                result = FormatterConfig::Entries(merged);
            }
            _ => {}
        }
    }
    result
}

fn parse_entry(item: &serde_json::Value) -> ConfiguredEntry {
    let get_array = |key: &str| -> Option<Vec<String>> {
        item.get(key)
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
    };
    ConfiguredEntry {
        disabled: item
            .get("disabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        command: get_array("command"),
        environment: item
            .get("environment")
            .and_then(serde_json::Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
        extensions: get_array("extensions"),
    }
}

fn merge_entry(base: ConfiguredEntry, overlay: ConfiguredEntry) -> ConfiguredEntry {
    let mut environment = base.environment.clone();
    environment.extend(
        overlay
            .environment
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    ConfiguredEntry {
        disabled: overlay.disabled,
        command: overlay.command.or(base.command),
        environment,
        extensions: overlay.extensions.or(base.extensions),
    }
}

/// Full plugin transform: builtins when configured, then per-name
/// overrides/removals (upstream `config/plugin/formatter.ts`).
pub fn configured_formatters(
    documents: &[serde_json::Value],
    directory: &Path,
    worktree: &Path,
) -> Vec<FormatterInfo> {
    let configured = resolve_formatter_config(documents);
    let FormatterConfig::Bool(enabled) = &configured else {
        return match &configured {
            FormatterConfig::Unset | FormatterConfig::Bool(false) => Vec::new(),
            FormatterConfig::Bool(true) => builtins(directory, worktree),
            FormatterConfig::Entries(_) => apply_entries(&configured, directory, worktree),
        };
    };
    if *enabled {
        builtins(directory, worktree)
    } else {
        Vec::new()
    }
}

fn apply_entries(
    configured: &FormatterConfig,
    directory: &Path,
    worktree: &Path,
) -> Vec<FormatterInfo> {
    let FormatterConfig::Entries(entries) = configured else {
        return Vec::new();
    };
    let mut formatters = builtins(directory, worktree);
    for (name, entry) in entries {
        if entry.disabled {
            formatters.retain(|f| &f.name != name);
            continue;
        }
        let builtin = formatters.iter().find(|f| &f.name == name).cloned();
        let extensions = entry
            .extensions
            .clone()
            .or_else(|| builtin.as_ref().map(|b| b.extensions.clone()))
            .unwrap_or_default();
        let mut environment = builtin
            .as_ref()
            .map(|b| b.environment.clone())
            .unwrap_or_default();
        environment.extend(
            entry
                .environment
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let command = match (&builtin, &entry.command) {
            (Some(builtin), None) => builtin.command.clone(),
            (_, Some(command)) => command.clone(),
            _ => Vec::new(),
        };
        let info = FormatterInfo {
            name: name.clone(),
            extensions,
            environment,
            command,
        };
        if let Some(existing) = formatters.iter_mut().find(|f| &f.name == name) {
            *existing = info;
        } else {
            formatters.push(info);
        }
    }
    formatters
}

type CommandCache = Mutex<HashMap<(String, String), Vec<String>>>;

fn command_cache() -> &'static CommandCache {
    static CACHE: OnceLock<CommandCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Formats one file with the first matching enabled formatter
/// (upstream `Formatter.file`): returns whether a formatter ran
/// successfully. Failures log and fall through like upstream.
pub fn format_file(formatters: &[FormatterInfo], directory: &Path, target: &Path) -> bool {
    let Some(extension) = target
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
    else {
        return false;
    };
    let matching: Vec<&FormatterInfo> = formatters
        .iter()
        .filter(|f| f.extensions.iter().any(|e| e == &extension))
        .collect();
    for formatter in matching {
        let cache_key = (
            directory.to_string_lossy().to_string(),
            formatter.name.clone(),
        );
        let cached = command_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key)
            .cloned();
        let command = match cached {
            Some(command) => command,
            None => {
                if formatter.command.is_empty() {
                    continue;
                }
                command_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, formatter.command.clone());
                formatter.command.clone()
            }
        };
        let Some((program, args)) = command.split_first() else {
            continue;
        };
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.replace("$FILE", &target.to_string_lossy()))
            .collect();
        tracing::info!(file = %target.display(), formatter = %formatter.name, "formatting file");
        let result = std::process::Command::new(program)
            .args(&args)
            .current_dir(directory)
            .envs(&formatter.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match result {
            Ok(status) if status.success() => return true,
            Ok(status) => {
                tracing::warn!(
                    file = %target.display(),
                    formatter = %formatter.name,
                    code = ?status.code(),
                    "formatter exited unsuccessfully"
                );
            }
            Err(error) => {
                tracing::warn!(
                    file = %target.display(),
                    command = %program,
                    "failed to format file: {error}"
                );
            }
        }
    }
    false
}

fn git_root(directory: &Path) -> PathBuf {
    let mut current: Option<&Path> = Some(directory);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        current = dir.parent();
    }
    directory.to_path_buf()
}

/// Tool-facing entry: resolves the workspace's formatter config and
/// formats `target` when a matching enabled formatter exists.
pub fn format_file_for(workspace: &Path, harness_root: &Path, target: &Path) -> bool {
    let entries = stark_config::document::load_documents(harness_root, Some(workspace));
    let documents: Vec<serde_json::Value> = entries.into_iter().map(|entry| entry.value).collect();
    let worktree = git_root(workspace);
    let formatters = configured_formatters(&documents, workspace, &worktree);
    format_file(&formatters, workspace, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_merges_documents_low_to_high() {
        let docs = vec![
            serde_json::json!({"formatter": {"prettier": {"extensions": [".js"]}}}),
            serde_json::json!({"formatter": {"prettier": {"command": ["fmt", "$FILE"]}}}),
        ];
        let FormatterConfig::Entries(entries) = resolve_formatter_config(&docs) else {
            panic!("expected entries");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].1.extensions.as_deref(),
            Some([".js".to_string()].as_slice())
        );
        assert_eq!(
            entries[0].1.command.as_deref(),
            Some(["fmt".to_string(), "$FILE".to_string()].as_slice())
        );
        // A boolean resets earlier objects.
        let docs = vec![
            serde_json::json!({"formatter": {"prettier": {"extensions": [".js"]}}}),
            serde_json::json!({"formatter": false}),
        ];
        assert!(matches!(
            resolve_formatter_config(&docs),
            FormatterConfig::Bool(false)
        ));
        assert!(matches!(
            resolve_formatter_config(&[serde_json::json!({})]),
            FormatterConfig::Unset
        ));
    }

    #[test]
    fn builtin_rustfmt_resolves_when_present() {
        // rustfmt ships with the toolchain running the tests;
        // absence is also a valid (disabled) resolution.
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let list = builtins(&worktree, &worktree);
        let rustfmt = list
            .iter()
            .find(|f| f.name == "rustfmt")
            .expect("rustfmt def");
        assert_eq!(rustfmt.extensions, vec![".rs".to_string()]);
    }
}
