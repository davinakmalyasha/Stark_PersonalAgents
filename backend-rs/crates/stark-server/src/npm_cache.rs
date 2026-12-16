//! Package plugin installation (upstream `Npm` service,
//! `packages/util/src/npm.ts`), backed by the `npm` CLI instead of
//! in-process Arborist.
//!
//! Layout mirrors upstream: `{cache}/npm/{key}/{generation}/
//! node_modules/{name}` with numeric timestamp generations,
//! `.staging-{ts}-{uuid}` build dirs renamed into place, the
//! previous generation retained when a staged revision matches,
//! and stale generations collected on update (keep newest two,
//! 7-day retention; staging 1h). Specs parse like
//! `npm-package-arg` for the registry/git shapes upstream's
//! `parse()` accepts; alias/file specs install with an undefined
//! target (name read back from the installed manifest).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Debug)]
pub struct NpmPackage {
    pub directory: String,
    pub name: String,
    pub version: Option<String>,
    pub revision: Option<String>,
}

#[derive(Clone, Debug)]
enum Target {
    Registry {
        name: String,
        spec: String,
        mutable: bool,
        follows: bool,
    },
    Git {
        name: Option<String>,
        slug: String,
        mutable: bool,
        follows: bool,
        reference: Option<String>,
    },
}

fn sanitize(pkg: &str) -> String {
    #[cfg(windows)]
    {
        pkg.chars()
            .map(|ch| {
                if matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (ch as u32) < 32 {
                    '_'
                } else {
                    ch
                }
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        pkg.to_string()
    }
}

fn is_commit(value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        (text.len() == 40 || text.len() == 64) && text.chars().all(|ch| ch.is_ascii_hexdigit())
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn git_slug(base: &str) -> String {
    let base_owned;
    let base = {
        let decoded = percent_decode(base);
        base_owned = decoded;
        base_owned.as_str()
    };
    let decoded_target = base.split('#').next().unwrap_or(base);
    let trimmed = if decoded_target.len() >= 4
        && decoded_target[decoded_target.len() - 4..].eq_ignore_ascii_case(".git")
    {
        &decoded_target[..decoded_target.len() - 4]
    } else {
        decoded_target
    };
    let last = trimmed
        .split(['/', ':', '\\'])
        .next_back()
        .unwrap_or("repository");
    let mut cleaned = String::new();
    let mut last_was_dash = false;
    for ch in last.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_') {
            cleaned.push(ch);
            last_was_dash = false;
        } else if !last_was_dash {
            cleaned.push('-');
            last_was_dash = true;
        }
    }
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "repository".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_git_spec(base: &str) -> bool {
    if base.starts_with("git+")
        || base.starts_with("git://")
        || base.starts_with("github:")
        || base.starts_with("gitlab:")
        || base.starts_with("bitbucket:")
        || base.starts_with("ssh://")
        || base.starts_with("git@")
        || base.to_lowercase().ends_with(".git")
    {
        return true;
    }
    // owner/repo shorthand (npm-package-arg git shorthand).
    let mut parts = base.split('/');
    if let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next())
        && !owner.is_empty()
        && !repo.is_empty()
        && !base.starts_with('@')
        && !base.starts_with('.')
        && !base.starts_with('/')
        && !owner.contains(':')
    {
        let valid = |part: &str| {
            part.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        };
        return valid(owner) && valid(repo);
    }
    false
}

fn valid_package_name(name: &str) -> bool {
    let parts: Vec<&str> = if let Some(scoped) = name.strip_prefix('@') {
        scoped.split('/').collect()
    } else {
        vec![name]
    };
    if parts.len() > 2 || parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    parts.iter().all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '~' | '-'))
    })
}

fn spec_is_version(spec: &str) -> bool {
    let trimmed = spec.strip_prefix('v').unwrap_or(spec);
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut segments = core.split('.');
    matches!(
        (segments.next(), segments.next(), segments.next(), segments.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && [a, b, c].iter().all(|s| s.chars().all(|ch| ch.is_ascii_digit()))
    )
}

/// Extracts the explicit package name from `name@git+...` /
/// `@scope/name@git+...` specs. Scp-style `git@host:path` has no
/// name (the `git` user is not a package name).
fn git_named_name(base: &str) -> Option<String> {
    let (name, rest) = if let Some(stripped) = base.strip_prefix('@') {
        let at = stripped.find('@')?;
        (&base[..at + 1], &stripped[at + 1..])
    } else {
        base.split_once('@')?
    };
    if name.is_empty() || name == "git" {
        return None;
    }
    (valid_package_name(name) && is_git_spec(rest)).then(|| name.to_string())
}

fn spec_is_tag(spec: &str) -> bool {
    !spec.is_empty()
        && spec
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn parse_target(pkg: &str) -> Option<Target> {
    let (base, committish) = match pkg.split_once('#') {
        Some((base, reference)) => (base, Some(reference.to_string())),
        None => (pkg, None),
    };
    if is_git_spec(base) {
        let mutable = !is_commit(committish.as_deref());
        let follows = committish
            .as_deref()
            .is_some_and(|reference| reference.starts_with("semver:"));
        return Some(Target::Git {
            name: git_named_name(base),
            slug: git_slug(base),
            mutable,
            follows,
            reference: if mutable { committish } else { None },
        });
    }
    // Registry: [name][@spec]; a bare name parses as range `*` in
    // npm-package-arg (written form only counts as mutable here the
    // way upstream's parse computes `mutable` from the npa type:
    // bare name -> type "range" -> mutable, but follows=false).
    let (name, raw_spec, written): (String, String, bool) = if let Some(stripped) =
        pkg.strip_prefix('@')
    {
        match stripped.split_once('/') {
            Some((scope, rest)) => match rest.rsplit_once('@') {
                Some((package, spec)) => (format!("@{scope}/{package}"), spec.to_string(), true),
                None => (pkg.to_string(), "latest".to_string(), false),
            },
            None => return None,
        }
    } else if let Some(at) = pkg.find('@') {
        (pkg[..at].to_string(), pkg[at + 1..].to_string(), true)
    } else {
        (pkg.to_string(), "latest".to_string(), false)
    };
    if !valid_package_name(&name) {
        return None;
    }
    // Aliases (`name@npm:<spec>`) are type "alias" in
    // npm-package-arg, which upstream parse() rejects; installs
    // still work through the undefined-target path in add().
    if raw_spec.starts_with("npm:") {
        return None;
    }
    // `file:` and remote-tarball specs are npa types "file"/"remote",
    // excluded by upstream parse()'s registry whitelist: they
    // install through the undefined-target path (update rejects).
    if raw_spec.starts_with("file:")
        || raw_spec.contains("://")
        || raw_spec.ends_with(".tgz")
        || raw_spec.ends_with(".tar.gz")
    {
        return None;
    }
    let spec_type = if !written {
        "range"
    } else if spec_is_version(&raw_spec) {
        "version"
    } else if spec_is_tag(&raw_spec) {
        "tag"
    } else {
        "range"
    };
    Some(Target::Registry {
        name: name.clone(),
        spec: if written {
            raw_spec.clone()
        } else {
            "latest".to_string()
        },
        mutable: spec_type != "version",
        // Upstream: only a written range or `@latest` follows.
        follows: written && (spec_type == "range" || (spec_type == "tag" && raw_spec == "latest")),
    })
}

fn target_name(target: &Option<Target>) -> Option<String> {
    match target {
        Some(Target::Registry { name, .. }) => Some(name.clone()),
        Some(Target::Git { name, .. }) => name.clone(),
        None => None,
    }
}

fn cache_key(pkg: &str, target: &Option<Target>) -> String {
    match target {
        Some(Target::Git { slug, .. }) => {
            let digest = stark_store::blob_hash(pkg.as_bytes());
            format!("git-{slug}-{}", &digest[..12])
        }
        Some(Target::Registry { name, spec, .. }) => sanitize(&format!("{name}@{spec}")),
        None => sanitize(pkg),
    }
}

fn cache_dir(cache_root: &Path, pkg: &str, target: &Option<Target>) -> PathBuf {
    cache_root.join("npm").join(cache_key(pkg, target))
}

fn generations(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    let mut numeric: Vec<String> = names
        .iter()
        .filter(|name| {
            !name.is_empty()
                && name.chars().all(|ch| ch.is_ascii_digit())
                && !names
                    .iter()
                    .any(|other| other == &format!("{name}.rejected"))
        })
        .cloned()
        .collect();
    numeric.sort_by_key(|name| name.parse::<i64>().unwrap_or(0));
    numeric
}

fn current_generation(dir: &Path) -> Option<PathBuf> {
    generations(dir)
        .last()
        .map(|generation| dir.join(generation))
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn installed_name(pkg: &str, root: &Path, target: &Option<Target>) -> String {
    if let Some(name) = target_name(target) {
        return name;
    }
    if let Some(manifest) = read_json(&root.join("package.json"))
        && let Some(first) = manifest
            .get("dependencies")
            .and_then(serde_json::Value::as_object)
            .and_then(|deps| deps.keys().next())
    {
        return first.clone();
    }
    pkg.to_string()
}

fn git_revision_from_resolved(resolved: &str) -> Option<String> {
    let at = resolved.rfind('#')?;
    let tail = &resolved[at + 1..];
    let commit = tail.split("::").next().unwrap_or(tail);
    ((commit.len() == 40 || commit.len() == 64) && commit.chars().all(|ch| ch.is_ascii_hexdigit()))
        .then(|| commit.to_string())
}

fn metadata(root: &Path, name: &str, dir: &Path, target: &Option<Target>) -> NpmPackage {
    let manifest = read_json(&dir.join("package.json"));
    let manifest_version = manifest.and_then(|value| {
        value
            .get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    });
    let revision = match target {
        Some(Target::Registry { .. }) => manifest_version.clone(),
        Some(Target::Git { .. }) => {
            let mut found = None;
            for lock_name in ["package-lock.json", "node_modules/.package-lock.json"] {
                if let Some(lock) = read_json(&root.join(lock_name))
                    && let Some(resolved) = lock["packages"]
                        .get(format!("node_modules/{name}").as_str())
                        .and_then(|entry| entry.get("resolved"))
                        .and_then(serde_json::Value::as_str)
                    && let Some(revision) = git_revision_from_resolved(resolved)
                {
                    found = Some(revision);
                    break;
                }
            }
            found
        }
        None => None,
    };
    let version = match target {
        Some(Target::Git { .. }) => revision.clone(),
        _ => manifest_version,
    };
    NpmPackage {
        directory: dir.to_string_lossy().to_string(),
        name: name.to_string(),
        version,
        revision,
    }
}

fn npm_binary() -> &'static str {
    if let Some(env) = std::env::var_os("STARK_NPM_BIN") {
        // Leak-free enough for a binary path: the env spelling is
        // process-lifetime configuration.
        return Box::leak(env.to_string_lossy().into_owned().into_boxed_str());
    }
    #[cfg(windows)]
    {
        "npm.cmd"
    }
    #[cfg(not(windows))]
    {
        "npm"
    }
}

static NPM_AVAILABLE: OnceLock<bool> = OnceLock::new();

pub fn npm_available() -> bool {
    *NPM_AVAILABLE.get_or_init(|| {
        let mut command = std::process::Command::new(npm_binary());
        command.arg("--version");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    })
}

fn run_npm(args: &[String]) -> Result<std::process::Output, String> {
    let mut command = std::process::Command::new(npm_binary());
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .output()
        .map_err(|error| format!("Failed to spawn npm: {error}"))
}

fn install_failed(pkg: &str, stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        format!("Failed to install {pkg}")
    } else {
        format!("Failed to install {pkg}: {trimmed}")
    }
}

fn dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn collect(dir: &Path) {
    let now = chrono::Utc::now().timestamp_millis();
    let completed = generations(dir);
    let keep: HashSet<String> = completed.iter().rev().take(2).cloned().collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let (timestamp, maximum_age) = if let Some(rest) = name.strip_prefix(".staging-") {
            match rest
                .split('-')
                .next()
                .and_then(|digits| digits.parse::<i64>().ok())
            {
                Some(ts) => (ts, 3_600_000),
                None => continue,
            }
        } else {
            let digits: String = name.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            let anchored = name == digits || name == format!("{digits}.rejected");
            match (anchored, digits.parse::<i64>()) {
                (true, Ok(ts)) if !digits.is_empty() => (ts, 7 * 24 * 60 * 60 * 1000),
                _ => continue,
            }
        };
        if keep.contains(&name) || now - timestamp <= maximum_age {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

fn install(
    cache_root: &Path,
    pkg: &str,
    target: &Option<Target>,
    dir: &Path,
    update: bool,
) -> Result<NpmPackage, String> {
    let lock = dir_lock(dir);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let active = current_generation(dir);
    let name = installed_name(pkg, active.as_deref().unwrap_or(dir), target);
    if let Some(active_dir) = &active
        && !update
        && active_dir.join("node_modules").join(&name).is_dir()
    {
        return Ok(metadata(
            active_dir,
            &name,
            &active_dir.join("node_modules").join(&name),
            target,
        ));
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Failed to install {}: {error}", dir.display()))?;
    let root = strip_verbatim_prefix(
        &std::fs::canonicalize(dir)
            .map_err(|error| format!("Failed to install {}: {error}", dir.display()))?,
    );
    let started_at = chrono::Utc::now().timestamp_millis();
    let staging = root.join(format!(".staging-{started_at}-{}", uuid::Uuid::new_v4()));
    let staged = install_staged(cache_root, pkg, target, dir, &root, &staging, update);
    let staged = match staged {
        Ok(staged) => staged,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if let Some(active_dir) = &active
        && let Some(active_revision) = metadata(
            active_dir,
            &name,
            &active_dir.join("node_modules").join(&name),
            target,
        )
        .revision
        && staged.revision.as_deref() == Some(active_revision.as_str())
        && staged.revision.is_some()
    {
        let _ = std::fs::remove_dir_all(&staging);
        return Ok(metadata(
            active_dir,
            &name,
            &active_dir.join("node_modules").join(&name),
            target,
        ));
    }
    let completed_at = chrono::Utc::now().timestamp_millis();
    let newest: i64 = generations(dir)
        .last()
        .and_then(|g| g.parse().ok())
        .unwrap_or(0);
    let generation = completed_at.max(newest + 1);
    let generation_dir = dir.join(generation.to_string());
    std::fs::rename(&staging, &generation_dir)
        .map_err(|error| format!("Failed to install {}: {error}", dir.display()))?;
    let mut result = staged;
    result.directory = generation_dir
        .join("node_modules")
        .join(result.name.clone())
        .to_string_lossy()
        .to_string();
    Ok(result)
}

fn install_staged(
    _cache_root: &Path,
    pkg: &str,
    target: &Option<Target>,
    dir: &Path,
    root: &Path,
    staging: &Path,
    update: bool,
) -> Result<NpmPackage, String> {
    std::fs::create_dir_all(staging)
        .map_err(|error| format!("Failed to install {}: {error}", dir.display()))?;
    let mut args: Vec<String> = vec![
        "install".to_string(),
        "--prefix".to_string(),
        staging.to_string_lossy().to_string(),
        "--ignore-scripts".to_string(),
        "--no-audit".to_string(),
        "--no-fund".to_string(),
        "--loglevel=error".to_string(),
        "--save-prod".to_string(),
    ];
    if update {
        args.push("--prefer-online".to_string());
    }
    args.push(pkg.to_string());
    let output = run_npm(&args).map_err(|error| install_failed(pkg, &error))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let _ = std::fs::remove_dir_all(staging);
        return Err(install_failed(pkg, &stderr));
    }
    let name = installed_name(pkg, staging, target);
    let package_dir = staging.join("node_modules").join(&name);
    if !package_dir.is_dir() {
        let _ = std::fs::remove_dir_all(staging);
        return Err(install_failed(pkg, ""));
    }
    let _ = root;
    Ok(metadata(staging, &name, &package_dir, target))
}

/// Upstream `Npm.add`: install (or reuse the current generation).
pub fn add(cache_root: &Path, pkg: &str) -> Result<NpmPackage, String> {
    if !npm_available() {
        return Err(format!(
            "Failed to install {pkg}: npm is not available on this server"
        ));
    }
    let target = parse_target(pkg);
    let dir = cache_dir(cache_root, pkg, &target);
    install(cache_root, pkg, &target, &dir, false)
}

/// Upstream `Npm.resolve`: current generation metadata without
/// installing (directory may not exist).
pub fn resolve(cache_root: &Path, pkg: &str) -> NpmPackage {
    let target = parse_target(pkg);
    let root = cache_dir(cache_root, pkg, &target);
    let generation = current_generation(&root);
    let name = installed_name(pkg, generation.as_deref().unwrap_or(&root), &target);
    let dir = generation
        .as_ref()
        .map(|g| g.join("node_modules").join(&name))
        .unwrap_or_else(|| root.join("node_modules").join(&name));
    if !dir.is_dir() {
        return NpmPackage {
            directory: dir.to_string_lossy().to_string(),
            name,
            version: None,
            revision: None,
        };
    }
    metadata(generation.as_deref().unwrap_or(&root), &name, &dir, &target)
}

/// Upstream `Npm.update`: reinstall (prefer-online), then collect
/// stale generations. Immutable specs just re-add.
pub fn update(cache_root: &Path, pkg: &str) -> Result<NpmPackage, String> {
    if !npm_available() {
        return Err(format!(
            "Failed to install {pkg}: npm is not available on this server"
        ));
    }
    let target = parse_target(pkg);
    let dir = cache_dir(cache_root, pkg, &target);
    let mutable = match &target {
        Some(Target::Registry { mutable, .. }) => *mutable,
        Some(Target::Git { mutable, .. }) => *mutable,
        None => {
            return Err(format!(
                "Failed to install {}: Package updates only support registry and Git package specs",
                dir.display()
            ));
        }
    };
    if !mutable {
        return add(cache_root, pkg);
    }
    let installed = install(cache_root, pkg, &target, &dir, true)?;
    collect(&dir);
    Ok(installed)
}

fn git_url_for_spec(pkg: &str) -> Option<(String, Option<String>)> {
    let (base, reference) = match pkg.split_once('#') {
        Some((base, reference)) => (base.to_string(), Some(reference.to_string())),
        None => (pkg.to_string(), None),
    };
    // Strip an explicit `name@` prefix (scoped-aware; scp-style
    // `git@host:path` keeps its full form for git itself).
    let spec = match git_named_name(&base) {
        Some(name) => {
            let rest = base.strip_prefix(&name)?.strip_prefix('@')?;
            rest.to_string()
        }
        None => base.clone(),
    };
    let with_git_suffix = |path: &str| -> String {
        if path.to_lowercase().ends_with(".git") {
            path.to_string()
        } else {
            format!("{path}.git")
        }
    };
    let url = if let Some(stripped) = spec.strip_prefix("git+") {
        stripped.to_string()
    } else if let Some(rest) = spec.strip_prefix("github:") {
        with_git_suffix(&format!("https://github.com/{rest}"))
    } else if let Some(rest) = spec.strip_prefix("gitlab:") {
        with_git_suffix(&format!("https://gitlab.com/{rest}"))
    } else if let Some(rest) = spec.strip_prefix("bitbucket:") {
        with_git_suffix(&format!("https://bitbucket.org/{rest}"))
    } else if !spec.contains("://") && !spec.starts_with("git@") && spec.matches('/').count() == 1 {
        with_git_suffix(&format!("https://github.com/{spec}"))
    } else {
        spec
    };
    Some((url, reference))
}

fn run_git_ls_remote(url: &str, pattern: Option<&str>) -> Result<String, String> {
    let mut command = std::process::Command::new("git");
    command.arg("ls-remote");
    if pattern.is_none() {
        command.arg("--tags");
    }
    command.arg(url);
    if let Some(pattern) = pattern {
        command.arg(pattern);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Picks the commit SHA for `refname` from `git ls-remote` output,
/// preferring a peeled annotated-tag line (`<ref>^{}`).
fn ls_remote_sha(output: &str, refname: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let (Some(sha), Some(reference)) = (fields.next(), fields.next()) else {
            continue;
        };
        let peeled = reference.strip_suffix("^{}").unwrap_or(reference) == refname
            || (refname != "HEAD"
                && reference
                    .strip_suffix("^{}")
                    .unwrap_or(reference)
                    .ends_with(&format!("/{refname}")));
        if peeled && reference.ends_with("^{}") {
            return Some(sha.to_string());
        }
        if fallback.is_none()
            && (reference == refname
                || (refname != "HEAD" && reference.ends_with(&format!("/{refname}"))))
        {
            fallback = Some(sha.to_string());
        }
    }
    if fallback.is_none() && refname == "HEAD" {
        // First line of a HEAD query is the HEAD sha.
        fallback = output
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().next().map(str::to_string));
    }
    fallback
}

#[derive(Clone, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<String>,
}

fn parse_semver(text: &str) -> Option<Semver> {
    let trimmed = text.trim().strip_prefix('v').unwrap_or(text.trim());
    let (core, prerelease) = match trimmed.split_once('-') {
        Some((core, pre)) => (core, pre.split('+').next().unwrap_or(pre)),
        None => (trimmed.split('+').next().unwrap_or(trimmed), ""),
    };
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        major,
        minor,
        patch,
        prerelease: if prerelease.is_empty() {
            Vec::new()
        } else {
            prerelease.split('.').map(str::to_string).collect()
        },
    })
}

fn cmp_semver(a: &Semver, b: &Semver) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)) {
        Ordering::Equal => {}
        other => return other,
    }
    match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for i in 0..a.prerelease.len().max(b.prerelease.len()) {
                let (Some(left), Some(right)) = (a.prerelease.get(i), b.prerelease.get(i)) else {
                    return a.prerelease.len().cmp(&b.prerelease.len());
                };
                let left_num: Option<u64> = left.parse().ok();
                let right_num: Option<u64> = right.parse().ok();
                let ordering = match (left_num, right_num) {
                    (Some(l), Some(r)) => l.cmp(&r),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => left.cmp(right),
                };
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            Ordering::Equal
        }
    }
}

fn semver_satisfies_comparator(version: &Semver, comparator: &str) -> bool {
    use std::cmp::Ordering;
    let comparator = comparator.trim();
    if comparator.is_empty() || comparator == "*" || comparator.eq_ignore_ascii_case("x") {
        return true;
    }
    // Hyphen range: `a - b`.
    if let Some((low, high)) = comparator.split_once(" - ") {
        let (Some(low), Some(high)) = (parse_semver(low.trim()), parse_semver(high.trim())) else {
            return false;
        };
        return cmp_semver(version, &low) != Ordering::Less
            && cmp_semver(version, &high) != Ordering::Greater;
    }
    let (operator, operand) = if let Some(rest) = comparator.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = comparator.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = comparator.strip_prefix('>') {
        (">", rest)
    } else if let Some(rest) = comparator.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = comparator.strip_prefix('~') {
        ("~", rest)
    } else if let Some(rest) = comparator.strip_prefix('^') {
        ("^", rest)
    } else if let Some(rest) = comparator.strip_prefix('=') {
        ("=", rest)
    } else {
        ("=", comparator)
    };
    let operand = operand.trim();
    // Wildcards: `1.2.x`, `1.x`.
    let segments: Vec<&str> = operand.split('.').collect();
    if segments
        .iter()
        .any(|segment| matches!(*segment, "x" | "X" | "*"))
    {
        let first_wild = segments
            .iter()
            .position(|segment| matches!(*segment, "x" | "X" | "*"))
            .unwrap_or(segments.len());
        let wanted: Vec<u64> = segments[..first_wild]
            .iter()
            .filter_map(|segment| segment.parse().ok())
            .collect();
        let actual = [version.major, version.minor, version.patch];
        return wanted
            .iter()
            .enumerate()
            .all(|(i, want)| actual[i] == *want);
    }
    let Some(target) = parse_semver(operand) else {
        return false;
    };
    let ordering = cmp_semver(version, &target);
    match operator {
        "=" => ordering == Ordering::Equal,
        ">" => ordering == Ordering::Greater,
        ">=" => ordering != Ordering::Less,
        "<" => ordering == Ordering::Less,
        "<=" => ordering != Ordering::Greater,
        "~" => {
            ordering != Ordering::Less
                && version.major == target.major
                && version.minor == target.minor
        }
        "^" => {
            if ordering == Ordering::Less {
                return false;
            }
            if target.major > 0 {
                version.major == target.major
            } else if target.minor > 0 {
                version.major == 0 && version.minor == target.minor
            } else {
                version.major == 0 && version.minor == 0 && version.patch == target.patch
            }
        }
        _ => false,
    }
}

fn semver_satisfies(version: &str, range: &str) -> bool {
    let Some(parsed) = parse_semver(version) else {
        return false;
    };
    range.split("||").any(|alternative| {
        alternative
            .split_whitespace()
            .all(|comparator| semver_satisfies_comparator(&parsed, comparator))
            // Hyphen ranges contain spaces; handle single-comparator
            // alternatives by trying the whole alternative first.
            || semver_satisfies_comparator(&parsed, alternative.trim())
    })
}

/// Resolves a git spec the way pacote would: `semver:` refs pick
/// the max satisfying tag; other refs resolve via ls-remote.
fn git_available_revision(pkg: &str, target_reference: Option<&str>) -> Result<String, String> {
    let (url, parsed_reference) =
        git_url_for_spec(pkg).ok_or_else(|| "Package revision not found".to_string())?;
    let reference = target_reference
        .map(str::to_string)
        .or(parsed_reference)
        .unwrap_or_else(|| "HEAD".to_string());
    if let Some(range) = reference.strip_prefix("semver:") {
        let output = run_git_ls_remote(&url, None)?;
        let mut best: Option<(Semver, String)> = None;
        let mut peeled: std::collections::HashMap<String, String> = Default::default();
        let mut direct: std::collections::HashMap<String, String> = Default::default();
        for line in output.lines() {
            let mut fields = line.split_whitespace();
            let (Some(sha), Some(reference)) = (fields.next(), fields.next()) else {
                continue;
            };
            if let Some(tag) = reference.strip_prefix("refs/tags/") {
                if let Some(tag) = tag.strip_suffix("^{}") {
                    peeled.insert(tag.to_string(), sha.to_string());
                } else {
                    direct.insert(tag.to_string(), sha.to_string());
                }
            }
        }
        for tag in direct.keys() {
            if !semver_satisfies(tag, range) {
                continue;
            }
            let Some(parsed) = parse_semver(tag) else {
                continue;
            };
            let sha = peeled.get(tag).or_else(|| direct.get(tag)).unwrap().clone();
            match &best {
                Some((best_version, _))
                    if cmp_semver(&parsed, best_version) != std::cmp::Ordering::Greater => {}
                _ => best = Some((parsed, sha)),
            }
        }
        return best
            .map(|(_, sha)| sha)
            .ok_or_else(|| "Package revision not found".to_string());
    }
    let output = run_git_ls_remote(&url, Some(&reference))?;
    ls_remote_sha(&output, &reference).ok_or_else(|| "Package revision not found".to_string())
}

/// Upstream `Npm.follows`: whether newer versions should install
/// on their own (registry range/@latest, git semver range, or a
/// git ref the remote lists as a branch).
pub fn follows(cache_root: &Path, pkg: &str) -> bool {
    let _ = cache_root;
    let Some(target) = parse_target(pkg) else {
        return false;
    };
    match &target {
        Target::Registry { follows, .. } => *follows,
        Target::Git {
            follows: parsed_follows,
            reference,
            ..
        } => {
            if *parsed_follows {
                return true;
            }
            let Some(reference) = reference else {
                return false;
            };
            let Some((url, _)) = git_url_for_spec(pkg) else {
                return false;
            };
            // A branch ref resolves under refs/heads/; tags do not.
            match run_git_ls_remote(&url, Some(reference)) {
                Ok(output) => output
                    .lines()
                    .any(|line| line.contains(&format!("refs/heads/{reference}"))),
                Err(_) => false,
            }
        }
    }
}

/// Upstream `Npm.reject`: mark the newest generation (when it is
/// `version`) rejected so the previous generation is current.
pub fn reject(cache_root: &Path, pkg: &str, version: &str) -> bool {
    let target = parse_target(pkg);
    let dir = cache_dir(cache_root, pkg, &target);
    let lock = dir_lock(&dir);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let completed = generations(&dir);
    if completed.len() < 2 {
        return false;
    }
    let Some(newest) = completed.last() else {
        return false;
    };
    let root = dir.join(newest);
    let name = installed_name(pkg, &root, &target);
    let entry = metadata(
        &root,
        &name,
        &root.join("node_modules").join(&name),
        &target,
    );
    if entry.version.as_deref() != Some(version) {
        return false;
    }
    std::fs::write(dir.join(format!("{newest}.rejected")), "").is_ok()
}

/// Whether an install/update for this package is currently running
/// (its directory lock is held).
pub fn is_updating(cache_root: &Path, pkg: &str) -> bool {
    let target = parse_target(pkg);
    let dir = cache_dir(cache_root, pkg, &target);
    let lock = dir_lock(&dir);
    matches!(lock.try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

/// Upstream `Npm.check`: whether a newer revision exists.
pub fn check(cache_root: &Path, pkg: &str) -> Result<bool, String> {
    let target = parse_target(pkg);
    let root = cache_dir(cache_root, pkg, &target);
    let Some(target) = target else {
        return Err(format!(
            "Failed to install {}: Package checks only support registry and Git package specs",
            root.display()
        ));
    };
    let mutable = match &target {
        Target::Registry { mutable, .. } => *mutable,
        Target::Git { mutable, .. } => *mutable,
    };
    if !mutable {
        return Ok(false);
    }
    let generation = current_generation(&root);
    let name = installed_name(
        pkg,
        generation.as_deref().unwrap_or(&root),
        &Some(target.clone()),
    );
    let installed = generation.as_ref().and_then(|g| {
        metadata(
            g,
            &name,
            &g.join("node_modules").join(&name),
            &Some(target.clone()),
        )
        .revision
    });
    let Some(installed) = installed else {
        return Err(format!(
            "Failed to install {}: Package is not installed: {pkg}",
            root.display()
        ));
    };
    let available = match &target {
        Target::Registry { .. } => {
            let output = run_npm(&[
                "view".to_string(),
                pkg.to_string(),
                "version".to_string(),
                "--json".to_string(),
            ])
            .map_err(|error| format!("Failed to install {}: {error}", root.display()))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(format!("Failed to install {}: {stderr}", root.display()));
            }
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            // `npm view pkg version --json` prints a JSON string (or
            // an array for ranges); take the last/resolved value.
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(serde_json::Value::String(version)) => Some(version),
                Ok(serde_json::Value::Array(items)) => items
                    .last()
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                _ => (!text.is_empty()).then_some(text),
            }
        }
        Target::Git {
            reference: target_reference,
            ..
        } => {
            let (url, parsed_reference) = git_url_for_spec(pkg).ok_or_else(|| {
                format!(
                    "Failed to install {}: Package revision not found: {pkg}",
                    root.display()
                )
            })?;
            let _ = url;
            let _ = parsed_reference;
            match git_available_revision(pkg, target_reference.as_deref()) {
                Ok(sha) => Some(sha),
                Err(error) => {
                    return Err(format!("Failed to install {}: {error}", root.display()));
                }
            }
        }
    };
    let Some(available) = available else {
        return Err(format!(
            "Failed to install {}: Package revision not found: {pkg}",
            root.display()
        ));
    };
    Ok(installed != available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_registry_specs() {
        match parse_target("acme-pkg").unwrap() {
            Target::Registry {
                name,
                spec,
                mutable,
                ..
            } => {
                assert_eq!(name, "acme-pkg");
                assert_eq!(spec, "latest");
                assert!(mutable);
            }
            other => panic!("{other:?}"),
        }
        match parse_target("@scope/acme@^1.2.0").unwrap() {
            Target::Registry {
                name,
                spec,
                mutable,
                ..
            } => {
                assert_eq!(name, "@scope/acme");
                assert_eq!(spec, "^1.2.0");
                assert!(mutable);
            }
            other => panic!("{other:?}"),
        }
        match parse_target("acme@1.2.3").unwrap() {
            Target::Registry { mutable, .. } => assert!(!mutable),
            other => panic!("{other:?}"),
        }
        assert!(parse_target("acme@npm:real@1.0.0").is_none());
        assert!(parse_target("not a spec!!").is_none());
    }

    #[test]
    fn parses_git_specs() {
        match parse_target("github:acme/plugin#main").unwrap() {
            Target::Git {
                slug,
                mutable,
                reference,
                ..
            } => {
                assert_eq!(slug, "plugin");
                assert!(mutable);
                assert_eq!(reference.as_deref(), Some("main"));
            }
            other => panic!("{other:?}"),
        }
        match parse_target("acme/plugin").unwrap() {
            Target::Git { slug, .. } => assert_eq!(slug, "plugin"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn cache_keys_match_upstream_shapes() {
        let registry = parse_target("acme-pkg@^1.0.0");
        assert_eq!(
            cache_key("acme-pkg@^1.0.0", &registry),
            sanitize("acme-pkg@^1.0.0")
        );
        let git = parse_target("github:acme/plugin#main");
        let key = cache_key("github:acme/plugin#main", &git);
        assert!(
            key.starts_with("git-plugin-") && key.len() == "git-plugin-".len() + 12,
            "{key}"
        );
    }

    #[test]
    fn parses_git_name_edges() {
        // Scp-style git@ has no package name (not "git").
        match parse_target("git@github.com:acme/plugin.git#main").unwrap() {
            Target::Git { name, slug, .. } => {
                assert_eq!(name, None);
                assert_eq!(slug, "plugin");
            }
            other => panic!("{other:?}"),
        }
        // Named git specs carry their name (scoped aware).
        match parse_target("acme@git+https://example.com/p.git").unwrap() {
            Target::Git { name, .. } => assert_eq!(name.as_deref(), Some("acme")),
            other => panic!("{other:?}"),
        }
        match parse_target("@scope/acme@git+https://example.com/p.git").unwrap() {
            Target::Git { name, .. } => assert_eq!(name.as_deref(), Some("@scope/acme")),
            other => panic!("{other:?}"),
        }
        // Named file:/tarball specs are undefined-target (None).
        assert!(parse_target("acme@file:/tmp/p.tgz").is_none());
        assert!(parse_target("acme@https://example.com/p.tgz").is_none());
    }

    #[test]
    fn semver_ranges_evaluate() {
        assert!(semver_satisfies("1.2.3", "^1.0.0"));
        assert!(!semver_satisfies("2.0.0", "^1.0.0"));
        assert!(semver_satisfies("0.2.5", "^0.2.3"));
        assert!(!semver_satisfies("0.3.0", "^0.2.3"));
        assert!(semver_satisfies("1.2.9", "~1.2.3"));
        assert!(!semver_satisfies("1.3.0", "~1.2.3"));
        assert!(semver_satisfies("1.5.0", ">=1.0.0 <2.0.0"));
        assert!(!semver_satisfies("2.0.0", ">=1.0.0 <2.0.0"));
        assert!(semver_satisfies("1.2.3", "1.2.x"));
        assert!(semver_satisfies("1.9.9", "1.x"));
        assert!(semver_satisfies("1.5.0", "1.2.3 - 2.0.0"));
        assert!(semver_satisfies("3.0.0", "^1.0.0 || ^3.0.0"));
        assert!(!semver_satisfies("1.2.3-alpha", "^1.2.3"));
        assert!(semver_satisfies("1.2.3", "*"));
    }

    #[test]
    fn directory_install_and_resolve_round_trip() {
        if !npm_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("mypkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            "{\"name\":\"acme-local-pkg\",\"version\":\"1.2.3\"}",
        )
        .unwrap();
        std::fs::write(pkg_dir.join("index.js"), "export default {};\n").unwrap();
        let cache = dir.path().join("cache");
        let spec = format!(
            "acme-local-pkg@file:{}",
            pkg_dir.to_string_lossy().replace('\\', "/")
        );
        let installed = add(&cache, &spec).expect("install local package");
        assert_eq!(installed.name, "acme-local-pkg");
        assert_eq!(installed.version.as_deref(), Some("1.2.3"));
        assert!(Path::new(&installed.directory).join("index.js").is_file());
        let resolved = resolve(&cache, &spec);
        assert_eq!(resolved.name, "acme-local-pkg");
        assert_eq!(resolved.version.as_deref(), Some("1.2.3"));
        // Immutable exact version (file: spec parses mutable in our
        // registry model, so only assert check does not error when
        // a registry version exists is skipped for file specs).
    }
}
