//! Shell selection, ported from
//! `vendor/opencode/packages/core/src/shell/select.ts`.
//!
//! Resolution priority mirrors upstream: an explicitly configured shell
//! (`STARK_SHELL` here; upstream reads it from config) wins, then
//! `$SHELL`, then platform candidates (Windows: pwsh → powershell →
//! Git Bash → cmd; unix: `/etc/shells`, then bash, then sh). The
//! `compat` priority additionally rejects shells upstream marks
//! incompatible (fish, nu).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShellPriority {
    #[default]
    Config,
    Compat,
}

#[derive(Debug, Clone)]
pub struct ShellItem {
    pub path: String,
    pub name: String,
    pub acceptable: bool,
}

/// A resolved program + argument prefix for spawning one command.
#[derive(Debug, Clone)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub login: bool,
}

struct Meta {
    deny: bool,
    login: bool,
    ps: bool,
}

fn meta(file: &str) -> Option<Meta> {
    match name(file).as_str() {
        "bash" | "dash" | "ksh" | "sh" | "zsh" => Some(Meta {
            deny: false,
            login: true,
            ps: false,
        }),
        "fish" => Some(Meta {
            deny: true,
            login: true,
            ps: false,
        }),
        "nu" => Some(Meta {
            deny: true,
            login: false,
            ps: false,
        }),
        "powershell" | "pwsh" => Some(Meta {
            deny: false,
            login: false,
            ps: true,
        }),
        _ => None,
    }
}

/// Base name of a shell file, lowercased, Windows-aware like upstream
/// (`C:\…\pwsh.exe` names `pwsh` even on a POSIX host).
pub fn name(file: &str) -> String {
    let file = file.trim();
    let windowsy = cfg!(windows)
        || file.contains('\\')
        || file.as_bytes().get(1) == Some(&b':')
        || file.to_ascii_lowercase().ends_with(".exe");
    let base = if windowsy {
        file.rsplit(['\\', '/']).next().unwrap_or(file).to_string()
    } else {
        Path::new(file)
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| file.to_string())
    };
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(&base)
        .to_string();
    base.to_ascii_lowercase()
}

pub fn login(file: &str) -> bool {
    meta(file).is_some_and(|meta| meta.login)
}

pub fn ps(file: &str) -> bool {
    meta(file).is_some_and(|meta| meta.ps)
}

pub fn compatible(file: &str) -> bool {
    !meta(file).is_some_and(|meta| meta.deny)
}

/// Argument vector for running `command` non-interactively (upstream
/// `ShellSelect.args`).
pub fn args(file: &str, command: &str) -> Vec<String> {
    let n = name(file);
    if n == "cmd" {
        vec!["/c".to_string(), command.to_string()]
    } else if ps(file) {
        vec![
            "-NoLogo".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            command.to_string(),
        ]
    } else if n == "zsh" {
        vec![
            "+o".to_string(),
            "nomatch".to_string(),
            "-c".to_string(),
            command.to_string(),
        ]
    } else {
        vec!["-c".to_string(), command.to_string()]
    }
}

fn is_file(path: &Path) -> bool {
    path.is_file()
}

fn is_absolute_any(file: &str) -> bool {
    Path::new(file).is_absolute()
        || (file.as_bytes().get(1) == Some(&b':')
            && matches!(file.as_bytes().get(2), Some(b'\\' | b'/')))
        || file.starts_with("\\")
}

/// PATH lookup with Windows PATHEXT handling, like upstream `which`.
pub fn find_executable(file: &str) -> Option<PathBuf> {
    let path = Path::new(file);
    if path.components().count() > 1 || is_absolute_any(file) {
        return is_file(path).then(|| path.to_path_buf());
    }
    let path_env = std::env::var_os("PATH")?;
    let candidates: Vec<String> = {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut candidates = vec![file.to_string()];
        #[cfg(windows)]
        {
            let has_ext = Path::new(file).extension().is_some();
            if !has_ext {
                let pathext =
                    std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
                for ext in pathext.split(';').filter(|ext| !ext.is_empty()) {
                    candidates.push(format!("{file}{ext}"));
                }
            }
        }
        candidates
    };
    for dir in std::env::split_paths(&path_env) {
        for candidate in &candidates {
            let full = dir.join(candidate);
            if is_file(&full) {
                return Some(full);
            }
        }
        // Windows allows bare names with a directory separator relative to PATH entries only via `full` above.
        let _ = &dir;
    }
    None
}

/// Git Bash location: explicit `STARK_GIT_BASH`, else `<git exe>/../../bin/bash.exe`.
pub fn gitbash() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("STARK_GIT_BASH")
        && !explicit.trim().is_empty()
    {
        let path = PathBuf::from(explicit.trim());
        if is_file(&path) {
            return Some(path);
        }
    }
    #[cfg(windows)]
    {
        let git = find_executable("git")?;
        let candidate = git.parent()?.parent()?.join("bin").join("bash.exe");
        if is_file(&candidate) && std::fs::metadata(&candidate).map(|m| m.len()).unwrap_or(0) > 0 {
            return Some(candidate);
        }
    }
    None
}

fn full(file: &str) -> String {
    #[cfg(windows)]
    {
        if name(file) == "bash"
            && let Some(git_bash) = gitbash()
        {
            let has_dir = Path::new(file)
                .parent()
                .is_some_and(|parent| !parent.as_os_str().is_empty());
            if !has_dir || is_absolute_any(file) {
                return git_bash.to_string_lossy().to_string();
            }
        }
    }
    let _ = file;
    file.to_string()
}

fn executable(file: &str) -> Option<String> {
    let resolved = full(file);
    if is_absolute_any(&resolved) {
        return is_file(Path::new(&resolved)).then_some(resolved);
    }
    find_executable(&resolved).map(|path| path.to_string_lossy().to_string())
}

#[cfg(windows)]
fn win_list() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: Option<String>| {
        if let Some(candidate) = candidate
            && !out.contains(&candidate)
        {
            out.push(candidate);
        }
    };
    push(find_executable("pwsh").map(|p| p.to_string_lossy().to_string()));
    push(find_executable("powershell").map(|p| p.to_string_lossy().to_string()));
    push(gitbash().map(|p| p.to_string_lossy().to_string()));
    let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
    push(Some(full(&comspec)));
    out
}

#[cfg(not(windows))]
fn unix_list() -> Vec<String> {
    if let Ok(text) = std::fs::read_to_string("/etc/shells") {
        let mut out: Vec<String> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if !line.is_empty()
                && !line.starts_with('#')
                && !out.iter().any(|existing| existing == line)
            {
                out.push(line.to_string());
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    vec![
        "/bin/bash".to_string(),
        "/bin/zsh".to_string(),
        "/bin/sh".to_string(),
    ]
}

fn fallback() -> String {
    #[cfg(target_os = "macos")]
    {
        return "/bin/zsh".to_string();
    }
    #[allow(unreachable_code)]
    find_executable("bash")
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

fn select(file: Option<&str>, compatible_only: bool) -> String {
    if let Some(file) = file.filter(|value| !value.trim().is_empty())
        && (!compatible_only || compatible(file))
        && let Some(shell) = executable(file)
    {
        return shell;
    }
    #[cfg(windows)]
    {
        if let Some(first) = win_list().into_iter().next() {
            return first;
        }
    }
    fallback()
}

static CACHE_CONFIG: Mutex<Option<String>> = Mutex::new(None);
static CACHE_COMPAT: Mutex<Option<String>> = Mutex::new(None);

/// Drops the resolve cache (upstream `ShellSelect.resolve.reset`).
pub fn reset_cache() {
    *CACHE_CONFIG.lock().unwrap() = None;
    *CACHE_COMPAT.lock().unwrap() = None;
}

fn configured_shell() -> Option<String> {
    std::env::var("STARK_SHELL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Resolve the shell program for a priority, mirroring upstream
/// `ShellSelect.resolve({priority})` with `STARK_SHELL` as the config point.
pub fn resolve(priority: ShellPriority) -> String {
    let compatible_only = priority == ShellPriority::Compat;
    if let Some(configured) = configured_shell() {
        return select(Some(&configured), compatible_only);
    }
    let cache = if compatible_only {
        &CACHE_COMPAT
    } else {
        &CACHE_CONFIG
    };
    if let Some(cached) = cache.lock().unwrap().clone() {
        return cached;
    }
    let env_shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let value = select(env_shell.as_deref(), compatible_only);
    *cache.lock().unwrap() = Some(value.clone());
    value
}

/// Candidate shells for pickers (`ShellSelect.list`).
pub fn list() -> Vec<ShellItem> {
    #[cfg(windows)]
    let candidates = win_list();
    #[cfg(not(windows))]
    let candidates = unix_list();
    candidates
        .into_iter()
        .filter_map(|shell| {
            let resolved = executable(&shell)?;
            let n = name(&resolved);
            let display = if find_executable(&n).is_some() {
                n.clone()
            } else {
                resolved.clone()
            };
            Some(ShellItem {
                acceptable: compatible(&resolved),
                path: resolved,
                name: display,
            })
        })
        .collect()
}

/// Full spawn spec for one non-interactive command.
pub fn spec_for_command(priority: ShellPriority, command: &str) -> ShellSpec {
    let program = resolve(priority);
    ShellSpec {
        args: args(&program, command),
        login: login(&program),
        program,
    }
}

/// Legacy Git-Bash spec used by internal (codemode/background) spawns that
/// historically assumed bash semantics.
pub fn legacy_bash_spec(command: &str) -> crate::processes::SpawnSpec {
    let program = crate::processes::find_bash().to_string_lossy().to_string();
    crate::processes::SpawnSpec::new(
        program,
        vec![
            "--noprofile".to_string(),
            "--norc".to_string(),
            "-c".to_string(),
            command.to_string(),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_windows_aware() {
        assert_eq!(name(r"C:\Program Files\PowerShell\7\pwsh.exe"), "pwsh");
        assert_eq!(name("/bin/bash"), "bash");
        assert_eq!(name("zsh"), "zsh");
        assert_eq!(name(r"D:\tools\fish.exe"), "fish");
    }

    #[test]
    fn meta_flags_match_upstream() {
        assert!(login("/bin/bash") && login("/usr/bin/zsh") && login("sh"));
        assert!(ps("pwsh") && ps(r"C:\pwsh.exe") && !ps("bash"));
        assert!(compatible("bash") && compatible("pwsh"));
        assert!(!compatible("fish") && !compatible("/usr/bin/nu"));
    }

    #[test]
    fn args_match_upstream_per_shell() {
        assert_eq!(args("bash", "ls"), vec!["-c", "ls"]);
        assert_eq!(args("cmd.exe", "ls"), vec!["/c", "ls"]);
        assert_eq!(
            args("pwsh", "ls"),
            vec!["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "ls"]
        );
        assert_eq!(args("/bin/zsh", "ls"), vec!["+o", "nomatch", "-c", "ls"]);
    }
}
