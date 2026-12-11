//! Process sandbox configuration and spawn hooks.
//!
//! Two axes:
//! - [`SandboxMode`]: what a child process may touch (read-only, workspace
//!   write, full access).
//! - [`ApprovalPolicy`]: when to ask the user before escalating.
//!
//! The hook ([`SandboxProfile::wrap_command`]) is applied to **every** process
//! Stark spawns (plain pipes and PTY). Linux plugs Landlock into that hook
//! directly (`STARK_LANDLOCK=1`). Windows has a real AppContainer backend
//! ([`appcontainer`]), but `std`/`tokio` `Command` exposes no
//! proc-thread-attribute API to attach it, so the legacy hook cannot enforce
//! there: those paths stay env-scrubbed only, are reported honestly as not
//! enforced, and strict mode refuses them. Enforcement on Windows happens
//! through `appcontainer::Prepared::spawn` instead. Platforms/backends that
//! cannot enforce report that instead of pretending otherwise.

use std::path::{Path, PathBuf};
use std::process::Command;

pub mod appcontainer;
pub mod netproxy;
pub mod process_tree;
pub mod secrets;

#[cfg(target_os = "linux")]
pub mod landlock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl SandboxMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "read_only" => Some(Self::ReadOnly),
            "workspace-write" | "workspace_write" | "workspace" => Some(Self::WorkspaceWrite),
            "danger-full-access" | "danger" | "full" | "none" => Some(Self::DangerFullAccess),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    pub fn from_env() -> Self {
        std::env::var("STARK_SANDBOX")
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or(Self::WorkspaceWrite)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalPolicy {
    Untrusted,
    OnFailure,
    OnRequest,
    Never,
}

impl ApprovalPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "untrusted" => Some(Self::Untrusted),
            "on-failure" | "on_failure" => Some(Self::OnFailure),
            "on-request" | "on_request" => Some(Self::OnRequest),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnFailure => "on-failure",
            Self::OnRequest => "on-request",
            Self::Never => "never",
        }
    }

    pub fn from_env() -> Self {
        std::env::var("STARK_APPROVAL")
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or(Self::OnRequest)
    }
}

/// Which isolation backend this build has. `none` means the hook reports the
/// mode to the model but cannot enforce it. On Windows the AppContainer
/// backend is present whenever it is not explicitly disabled; see
/// [`enforced`] for why that does not make the legacy `Command` hook enforced.
pub fn backend_name() -> &'static str {
    if cfg!(target_os = "linux") && landlock_enabled() {
        "landlock (opt-in)"
    } else if cfg!(windows) && appcontainer::enabled() {
        "appcontainer"
    } else if cfg!(windows) {
        "none (AppContainer disabled: STARK_APPCONTAINER=0)"
    } else if cfg!(target_os = "linux") {
        "none (Landlock opt-in: STARK_LANDLOCK=1)"
    } else if cfg!(target_os = "macos") {
        "none (Seatbelt pending)"
    } else {
        "none"
    }
}

#[cfg(target_os = "linux")]
fn landlock_enabled() -> bool {
    landlock::enabled()
}

#[cfg(not(target_os = "linux"))]
fn landlock_enabled() -> bool {
    false
}

/// True only when the `wrap_command`/`wrap_tokio_command` hook itself
/// enforces the profile for a plain `Command` spawn. That is Linux Landlock
/// (opt-in). It is deliberately *false* on Windows even though the
/// AppContainer backend exists: std/tokio `Command` cannot carry
/// `SECURITY_CAPABILITIES`, so claiming enforcement there would be false,
/// and [`ensure_enforced`] must keep refusing those spawns in strict mode.
/// Use [`appcontainer::would_enforce`] for the direct-spawn path.
pub fn enforced() -> bool {
    landlock_enabled()
}

#[derive(Clone, Debug)]
pub struct SandboxProfile {
    pub mode: SandboxMode,
    pub approval: ApprovalPolicy,
    pub workspace: PathBuf,
    pub network: bool,
}

impl SandboxProfile {
    pub fn from_env(workspace: impl Into<PathBuf>) -> Self {
        let network = std::env::var("STARK_SANDBOX_NETWORK")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "on" | "1" | "true"
                )
            })
            .unwrap_or(false);
        Self {
            mode: SandboxMode::from_env(),
            approval: ApprovalPolicy::from_env(),
            workspace: workspace.into(),
            network,
        }
    }

    pub fn new(workspace: impl Into<PathBuf>, mode: SandboxMode) -> Self {
        Self {
            mode,
            approval: ApprovalPolicy::OnRequest,
            workspace: workspace.into(),
            network: false,
        }
    }

    /// Apply the sandbox hook to a std process. Every spawn path must call
    /// this; a spawn that skips it escapes the policy. Secrets are scrubbed
    /// first so children never inherit provider keys. On Windows this hook
    /// cannot attach AppContainer attributes to a `Command` (documented
    /// non-enforcement); use `appcontainer::Prepared::spawn` there instead.
    pub fn wrap_command(&self, command: &mut Command) {
        secrets::scrub_command(command);
        for (key, value) in self.env() {
            command.env(key, value);
        }
        backend::wrap(command, self);
    }

    /// Tokio variant used by the process manager. Also scrubs secrets.
    pub fn wrap_tokio_command(&self, command: &mut tokio::process::Command) {
        secrets::scrub_tokio_command(command);
        for (key, value) in self.env() {
            command.env(key, value);
        }
        backend::wrap_tokio(command, self);
    }

    /// Environment pairs for spawn paths that build their own command
    /// (portable-pty's CommandBuilder).
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("STARK_SANDBOX_MODE", self.mode.as_str().to_string()),
            ("STARK_APPROVAL", self.approval.as_str().to_string()),
            (
                "STARK_SANDBOX_NETWORK",
                if self.network { "on" } else { "off" }.to_string(),
            ),
        ];
        // Standard proxy variables are honored by curl, git, npm, pip, cargo,
        // and most language HTTP clients. The proxy denies all destinations
        // when network is off, so an accidental direct request fails closed.
        if let Some(proxy) = netproxy::url() {
            for (key, value) in proxy_env(proxy) {
                env.push((key, value));
            }
        }
        env
    }

    /// One prompt line that states the truth: requested mode, real backend,
    /// network gate, and whether filesystem enforcement is active.
    pub fn prompt_line(&self) -> String {
        let enforcement = if enforced() {
            "filesystem enforced"
        } else if cfg!(windows)
            && appcontainer::enabled()
            && self.mode != SandboxMode::DangerFullAccess
        {
            "filesystem not enforced via the Command/PTY hook (AppContainer available for direct spawns; strict mode refuses Command spawns)"
        } else {
            "filesystem not enforced (no OS backend in this build)"
        };
        let egress = if netproxy::url().is_some() {
            "egress through policy proxy"
        } else {
            "no egress proxy"
        };
        format!(
            "Sandbox: {mode} requested, network {network}, backend {backend} — {enforcement}; process tree contained; {egress}.",
            mode = self.mode.as_str(),
            network = if self.network { "on" } else { "off" },
            backend = backend_name(),
            enforcement = enforcement,
        )
    }
}

impl Default for SandboxProfile {
    fn default() -> Self {
        Self {
            mode: SandboxMode::WorkspaceWrite,
            approval: ApprovalPolicy::OnRequest,
            workspace: PathBuf::from("."),
            network: false,
        }
    }
}

mod backend {
    use super::SandboxProfile;
    use std::process::Command;

    /// Kernel enforcement hook. On Linux with `STARK_LANDLOCK=1` the child is
    /// confined before exec. On Windows a `Command` cannot carry
    /// proc-thread attributes, so this is a documented no-op (env scrubbing
    /// already happened above) and strict mode refuses such spawns via
    /// `ensure_enforced`; the AppContainer direct-spawn path is the
    /// enforcement point there. Otherwise a no-op the prompt reports
    /// honestly as "not enforced".
    pub fn wrap(command: &mut Command, profile: &SandboxProfile) {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            if let Some(prepared) = super::landlock::Prepared::for_profile(profile) {
                // SAFETY: the closure only performs syscalls on buffers prepared
                // in the parent; no allocation or locking happens after fork.
                unsafe {
                    command.pre_exec(move || prepared.apply());
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = command;
            super::appcontainer::note_command_hook_fallback(profile);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = (command, profile);
    }

    pub fn wrap_tokio(command: &mut tokio::process::Command, profile: &SandboxProfile) {
        #[cfg(target_os = "linux")]
        {
            if let Some(prepared) = super::landlock::Prepared::for_profile(profile) {
                // SAFETY: see `wrap`; the closure is syscall-only.
                unsafe {
                    command.pre_exec(move || prepared.apply());
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = command;
            super::appcontainer::note_command_hook_fallback(profile);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = (command, profile);
    }
}

/// Convenience for callers that only have a workspace path.
pub fn for_workspace(workspace: &Path) -> SandboxProfile {
    SandboxProfile::from_env(workspace)
}

/// Opt-in fail-closed mode. When `STARK_SANDBOX_STRICT=1`, shell spawns are
/// refused unless a real OS filesystem backend is active. Default is off so a
/// machine without AppContainer/Seatbelt/Landlock can still run; the prompt
/// continues to say filesystem enforcement is unavailable.
pub fn strict() -> bool {
    std::env::var("STARK_SANDBOX_STRICT")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Pure strict-mode decision, separated from env reads for tests.
fn strict_refusal(strict: bool, mode: SandboxMode, enforced: bool) -> Option<String> {
    if strict && mode != SandboxMode::DangerFullAccess && !enforced {
        Some(format!(
            "STARK_SANDBOX_STRICT is set but the {0} filesystem backend is not enforcing \
             this spawn path. Use danger-full-access explicitly, enable the platform \
             backend (STARK_LANDLOCK=1 on Linux), or use the AppContainer direct \
             spawn path on Windows.",
            backend_name()
        ))
    } else {
        None
    }
}

/// Returns an error when strict mode is on and the requested mode cannot be
/// enforced by this build for the legacy `Command` spawn path.
/// `danger-full-access` is always allowed. On Windows this refuses in strict
/// mode even though AppContainer exists, because a `Command` spawn cannot be
/// containerized; callers using `appcontainer::Prepared::spawn` must gate on
/// `appcontainer::ensure_enforceable` instead.
pub fn ensure_enforced(workspace: &Path) -> Result<(), String> {
    let profile = SandboxProfile::from_env(workspace);
    match strict_refusal(strict(), profile.mode, enforced()) {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// Whether model-spawned processes may reach the network.
pub fn network_enabled() -> bool {
    netproxy::network_enabled()
}

fn proxy_env(proxy: &str) -> Vec<(&'static str, String)> {
    // Clear inherited NO_PROXY so a provider cannot exempt itself from policy.
    vec![
        ("HTTP_PROXY", proxy.to_string()),
        ("HTTPS_PROXY", proxy.to_string()),
        ("ALL_PROXY", proxy.to_string()),
        ("http_proxy", proxy.to_string()),
        ("https_proxy", proxy.to_string()),
        ("all_proxy", proxy.to_string()),
        ("NO_PROXY", String::new()),
        ("no_proxy", String::new()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_parse_and_round_trip() {
        assert_eq!(SandboxMode::parse("read-only"), Some(SandboxMode::ReadOnly));
        assert_eq!(
            SandboxMode::parse("workspace-write"),
            Some(SandboxMode::WorkspaceWrite)
        );
        assert_eq!(
            SandboxMode::parse("danger-full-access"),
            Some(SandboxMode::DangerFullAccess)
        );
        assert_eq!(SandboxMode::parse("bogus"), None);
        for mode in [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::DangerFullAccess,
        ] {
            assert_eq!(SandboxMode::parse(mode.as_str()), Some(mode));
        }
    }

    #[test]
    fn approval_policies_parse() {
        assert_eq!(
            ApprovalPolicy::parse("on-failure"),
            Some(ApprovalPolicy::OnFailure)
        );
        assert_eq!(ApprovalPolicy::parse("never"), Some(ApprovalPolicy::Never));
        assert_eq!(ApprovalPolicy::parse("sometimes"), None);
    }

    #[test]
    fn prompt_line_is_honest_about_enforcement() {
        let profile = SandboxProfile::new("/tmp/project", SandboxMode::WorkspaceWrite);
        let line = profile.prompt_line();
        assert!(line.contains("workspace-write"));
        assert!(line.contains("network off"));
        if enforced() {
            assert!(line.contains("filesystem enforced"), "{line}");
            assert!(!line.contains("not enforced"), "{line}");
        } else {
            assert!(line.contains("not enforced"), "{line}");
        }
    }

    #[test]
    fn strict_refusal_covers_command_hook_paths() {
        // Non-strict never refuses; full access always passes.
        assert!(strict_refusal(false, SandboxMode::WorkspaceWrite, false).is_none());
        assert!(strict_refusal(true, SandboxMode::DangerFullAccess, false).is_none());
        // Strict + confined mode + a hook path that cannot enforce refuses.
        // (Windows Command spawns land here; the direct AppContainer path
        // has its own gate in `appcontainer::ensure_enforceable`.)
        for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
            let message = strict_refusal(true, mode, false).expect("must refuse");
            assert!(message.contains("STARK_SANDBOX_STRICT"), "{message}");
        }
        assert!(strict_refusal(true, SandboxMode::WorkspaceWrite, true).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_backend_is_appcontainer_when_enabled() {
        if std::env::var_os("STARK_APPCONTAINER").is_none() {
            assert_eq!(backend_name(), "appcontainer");
        }
    }

    #[test]
    fn wrapped_child_receives_sandbox_env() {
        let profile = SandboxProfile::new(".", SandboxMode::ReadOnly);
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "echo %STARK_SANDBOX_MODE%"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "printf %s \"$STARK_SANDBOX_MODE\""]);
            command
        };
        profile.wrap_command(&mut command);
        let output = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "read-only",
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn wrap_sets_sandbox_env_for_children() {
        let profile = SandboxProfile::new("/tmp/project", SandboxMode::ReadOnly);
        let mut command = Command::new("bash");
        profile.wrap_command(&mut command);
        let envs: Vec<String> = command
            .get_envs()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    key.to_string_lossy(),
                    value
                        .map(|value| value.to_string_lossy().to_string())
                        .unwrap_or_default()
                )
            })
            .collect();
        assert!(
            envs.iter()
                .any(|entry| entry == "STARK_SANDBOX_MODE=read-only")
        );
        assert!(
            envs.iter()
                .any(|entry| entry == "STARK_SANDBOX_NETWORK=off")
        );
    }
}
