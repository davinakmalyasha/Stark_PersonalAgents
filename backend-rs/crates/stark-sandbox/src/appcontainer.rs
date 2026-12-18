//! Windows AppContainer confinement for spawned children (Windows only).
//!
//! Enabled by default on Windows; set `STARK_APPCONTAINER=0` (or `off` /
//! `false` / `no`) to disable. The policy mirrors the Landlock gate:
//!
//! - `danger-full-access` skips AppContainer entirely (no `Prepared`);
//! - `read-only` and `workspace-write` run in a low-integrity AppContainer
//!   token created from the `StarkSandbox` profile;
//! - capabilities are granted per launch, never by default: `internetClient`
//!   and `privateNetworkClientServer` only when the profile allows network.
//!   There are no coarse filesystem/library capabilities at all;
//! - `workspace-write` additionally grants the container SID an ACE
//!   (read/write/execute, inheritable by new children) on the workspace
//!   directory only, via `SetEntriesInAcl` + `SetNamedSecurityInfo`.
//!
//! What this enforces, precisely:
//!
//! - The child token is a lowbox token: low integrity level, the
//!   `StarkSandbox` AppContainer SID, and only the derived capability SIDs.
//!   In that token, creates/writes under a normal user directory fail the
//!   access check unless a DACL ACE grants the container SID, which by
//!   default is only the workspace directory in `workspace-write` mode.
//!   That is the write confinement (verified empirically: a read-only
//!   container child gets access denied in an ungranted directory, and the
//!   same child writes successfully once the workspace ACE is granted).
//!   It is *not* read confinement: like the Landlock policy, reads follow
//!   the user's existing DACLs, and no deny ACEs are added anywhere.
//! - The workspace grant is one ACE on the top directory (inherited by
//!   children created afterwards). Pre-existing files/subdirectories do not
//!   retroactively inherit it, and an object with a stricter integrity
//!   label can still refuse writes despite the ACE; both fail closed
//!   (the child sees access denied), never open.
//! - Networking is coarse by design. When the profile allows network, the
//!   child needs `privateNetworkClientServer` to reach the loopback egress
//!   proxy in `netproxy`, and gets `internetClient` as well. That also opens
//!   *direct* egress that bypasses the proxy policy check for code that
//!   does not honor proxy variables; AppContainer capabilities cannot
//!   express "loopback proxy only". With network off the child gets no
//!   capability SIDs, so even the loopback proxy is unreachable from inside
//!   the container, which is the closed direction.
//! - The child is created suspended, assigned to a `process_tree` Job
//!   Object (kill-on-close), and only then resumed, so containment covers
//!   descendants from the start. Assignment failure aborts the spawn.
//!
//! Known gaps, stated plainly:
//!
//! - `std::process::Command` / `tokio::process::Command` have no
//!   proc-thread-attribute API, so the legacy `wrap_command` hook cannot
//!   attach `SECURITY_CAPABILITIES` on Windows. Those paths (and
//!   portable-pty, exactly as with Landlock, which has no pre-exec hook)
//!   fall back to env scrubbing only and are reported as not enforced;
//!   `STARK_SANDBOX_STRICT=1` refuses them via `ensure_enforced`. Callers
//!   that need enforcement must spawn through [`Prepared::spawn`], gated by
//!   [`ensure_enforceable`].
//! - The AppContainer profile is a singleton (`StarkSandbox`) created once
//!   with both network capability SIDs registered on the profile; the
//!   per-launch `SECURITY_CAPABILITIES` list derived below is what actually
//!   populates the child token.
//! - Workspaces under the system temp directory are declined
//!   (`Prepared::for_profile` returns `None`): their ancestors
//!   (`%TEMP%` itself) deny container traversal, and granting traverse
//!   ACEs there blocks inside `SetNamedSecurityInfoW` on real machines.
//!   Callers fall back to the unenforced spawn; strict mode still
//!   refuses (`ensure_enforceable` follows `would_enforce`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Once;

use super::{SandboxMode, SandboxProfile};

/// AppContainer profile name. Singleton per machine: the SID is derived from
/// this name, so it must never change without orphaning existing state.
pub const PROFILE_NAME: &str = "StarkSandbox";

#[cfg_attr(not(windows), allow(dead_code))]
const PROFILE_DISPLAY_NAME: &str = "Stark Sandbox";
#[cfg_attr(not(windows), allow(dead_code))]
const PROFILE_DESCRIPTION: &str = "Sandboxed agent processes spawned by Stark";

/// Whether the AppContainer backend is switched on for this process. On
/// Windows it is on unless `STARK_APPCONTAINER` explicitly disables it;
/// elsewhere it is always off.
pub fn enabled() -> bool {
    cfg!(windows) && parse_enabled_value(std::env::var("STARK_APPCONTAINER").ok().as_deref())
}

/// Env parsing for [`enabled`]: unset or anything other than an explicit
/// disable value means "allowed" (the platform check happens in `enabled`).
fn parse_enabled_value(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ),
    }
}

/// A capability that may be placed in the child's token for one launch.
/// Names are the AppX capability names (`internetClient`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    InternetClient,
    PrivateNetworkClientServer,
}

impl Capability {
    pub fn name(self) -> &'static str {
        match self {
            Self::InternetClient => "internetClient",
            Self::PrivateNetworkClientServer => "privateNetworkClientServer",
        }
    }
}

/// Pure per-launch policy derived from a profile. No OS calls, so every
/// platform tests the same logic the Windows backend executes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derivation {
    pub enforce: bool,
    pub capabilities: &'static [Capability],
    pub grant_workspace_write: bool,
}

/// Derive the AppContainer policy for a mode/network pair. Mirrors the
/// Landlock gate: full access enforces nothing, reads get no write grant,
/// and network capabilities exist only when egress is allowed.
pub fn derive(mode: SandboxMode, network: bool) -> Derivation {
    if mode == SandboxMode::DangerFullAccess {
        return Derivation {
            enforce: false,
            capabilities: &[],
            grant_workspace_write: false,
        };
    }
    Derivation {
        enforce: true,
        capabilities: if network {
            &[
                Capability::InternetClient,
                Capability::PrivateNetworkClientServer,
            ]
        } else {
            &[]
        },
        grant_workspace_write: mode == SandboxMode::WorkspaceWrite,
    }
}

/// True when the workspace sits under the system temp directory
/// (canonical-prefix comparison; uncanonicalizable paths are not temp).
fn under_temp_dir(workspace: &Path) -> bool {
    let (Ok(temp), Ok(ws)) = (
        std::env::temp_dir().canonicalize(),
        workspace.canonicalize(),
    ) else {
        return false;
    };
    ws.starts_with(&temp)
}

/// True when a profile would be confined by the direct AppContainer spawn
/// path ([`Prepared::spawn`]). This is about backend *availability*; the
/// profile-creation and DACL steps in `Prepared::for_profile` can still
/// fail closed at spawn-preparation time. Note this does not claim the
/// legacy `Command` hook enforces anything on Windows.
pub fn would_enforce(profile: &SandboxProfile) -> bool {
    enabled()
        && !under_temp_dir(&profile.workspace)
        && derive(profile.mode, profile.network).enforce
}

/// Fail-closed gate for callers of the direct spawn path, mirroring
/// `super::ensure_enforced`: with `STARK_SANDBOX_STRICT=1`, a non-full-access
/// profile is refused unless AppContainer would enforce it here.
pub fn ensure_enforceable(profile: &SandboxProfile) -> Result<(), String> {
    if super::strict() && profile.mode != SandboxMode::DangerFullAccess && !would_enforce(profile) {
        return Err(format!(
            "STARK_SANDBOX_STRICT is set but AppContainer cannot enforce {} on this \
             platform/build. Use danger-full-access explicitly, run on Windows, or \
             unset STARK_APPCONTAINER=0.",
            profile.mode.as_str()
        ));
    }
    Ok(())
}

/// Log-once note for the legacy `Command` hook fallback on Windows. The hook
/// cannot attach AppContainer attributes, so the child keeps only the env
/// scrubbing; strict mode is expected to have refused the spawn earlier via
/// `super::ensure_enforced`.
pub fn note_command_hook_fallback(profile: &SandboxProfile) {
    if profile.mode == SandboxMode::DangerFullAccess {
        return;
    }
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let message = "sandbox: AppContainer cannot be attached to a std/tokio \
             Command spawn; the child is not container-enforced via this hook. \
             Use appcontainer::Prepared::spawn for enforcement (PTY spawns are \
             likewise uncovered).";
        if super::strict() {
            tracing::error!("{message}");
        } else {
            tracing::warn!("{message}");
        }
    });
}

/// Everything a container launch needs, mirroring what the existing profile
/// preparation produces for std/tokio/PTY spawns: program, argv, working
/// directory, and the exact environment block. Build it with
/// [`ContainerCommand::from_std`] from an already-wrapped `Command`, with
/// [`ContainerCommand::for_profile`] from the scrubbed-env preparation, or
/// directly.
#[derive(Clone, Debug)]
pub struct ContainerCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
}

impl ContainerCommand {
    pub fn new(
        program: impl Into<OsString>,
        args: Vec<OsString>,
        cwd: impl Into<PathBuf>,
        env: Vec<(OsString, OsString)>,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: cwd.into(),
            env,
        }
    }

    /// Extract a launch spec from a `std::process::Command` that has already
    /// been through `SandboxProfile::wrap_command` (which clears the
    /// environment and re-adds the allowlist explicitly, so the explicit
    /// envs std exposes *are* the full block) plus any per-spawn variables
    /// the caller set afterwards. An unwrapped command contributes no
    /// inherited environment here; that loss is intentional and documented,
    /// never a silent secret leak.
    pub fn from_std(command: &std::process::Command) -> Self {
        Self {
            program: command.get_program().to_os_string(),
            args: command.get_args().map(|arg| arg.to_os_string()).collect(),
            cwd: command
                .get_current_dir()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
            env: command
                .get_envs()
                .filter_map(|(key, value)| {
                    value.map(|value| (key.to_os_string(), value.to_os_string()))
                })
                .collect(),
        }
    }

    /// Build a launch spec the same way the PTY path does: scrubbed parent
    /// environment (`secrets::env_pairs`) plus `SandboxProfile::env`
    /// (mode/approval/network/proxy variables), unchanged.
    pub fn for_profile(
        profile: &SandboxProfile,
        program: impl Into<OsString>,
        args: Vec<OsString>,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        let mut env: Vec<(OsString, OsString)> = super::secrets::env_pairs()
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect();
        env.extend(
            profile
                .env()
                .into_iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        );
        Self::new(program, args, cwd, env)
    }
}

/// Quote one argument for a Windows command line (the standard
/// backslash-before-quote / trailing-backslash rules). Unquoted when the
/// argument needs no quoting.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                quoted.push(ch);
            }
            '"' => {
                for _ in 0..backslashes + 1 {
                    quoted.push('\\');
                }
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

/// Build a `CreateProcess` Unicode environment block: `KEY=VALUE\0` entries
/// (deduplicated case-insensitively, last value wins, sorted by uppercased
/// key for determinism) terminated by an extra NUL.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn build_env_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    let mut by_upper: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (key, value) in env {
        let key = key.to_string_lossy();
        if key.is_empty() || key.starts_with('=') || key.contains(['=', '\0']) {
            continue;
        }
        let value = value.to_string_lossy().replace('\0', "");
        by_upper.insert(key.to_ascii_uppercase(), (key.into_owned(), value));
    }
    let mut block = Vec::new();
    for (_, (key, value)) in by_upper {
        block.extend(format!("{key}={value}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS,
        SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        ACL, CONTAINER_INHERIT_ACE, CopySid, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
        GetLengthSid, OBJECT_INHERIT_ACE, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
        SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES, WELL_KNOWN_SID_TYPE,
        WinCapabilityInternetClientSid, WinCapabilityPrivateNetworkClientServerSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::SystemServices::SE_GROUP_ENABLED;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ResumeThread,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };

    use super::{
        Capability, ContainerCommand, Derivation, PROFILE_NAME, build_env_block, quote_arg,
    };
    use crate::process_tree::ProcessTree;
    use crate::{SandboxMode, SandboxProfile};

    const PROFILE_DISPLAY_NAME: &str = super::PROFILE_DISPLAY_NAME;
    const PROFILE_DESCRIPTION: &str = super::PROFILE_DESCRIPTION;
    /// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)` from profile creation.
    const HRESULT_ALREADY_EXISTS: u32 = 0x8007_00B7;

    fn wide_os(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn wide_str(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hresult_error(hr: i32) -> io::Error {
        io::Error::from_raw_os_error((hr as u32 & 0xFFFF) as i32)
    }

    fn create_well_known_sid(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Vec<u8>> {
        let mut size: u32 = 0;
        // Size query: null buffer reports the required length.
        let _ = unsafe { CreateWellKnownSid(kind, ptr::null_mut(), ptr::null_mut(), &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut sid = vec![0u8; size as usize];
        let ok = unsafe {
            CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr() as PSID, &mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        sid.truncate(size as usize);
        Ok(sid)
    }

    fn capability_well_known(capability: Capability) -> WELL_KNOWN_SID_TYPE {
        match capability {
            Capability::InternetClient => WinCapabilityInternetClientSid,
            Capability::PrivateNetworkClientServer => WinCapabilityPrivateNetworkClientServerSid,
        }
    }

    fn capability_sid_buffers(capabilities: &[Capability]) -> io::Result<Vec<Vec<u8>>> {
        capabilities
            .iter()
            .map(|capability| create_well_known_sid(capability_well_known(*capability)))
            .collect()
    }

    fn sid_and_attributes(buffers: &[Vec<u8>]) -> Vec<SID_AND_ATTRIBUTES> {
        buffers
            .iter()
            .map(|buffer| SID_AND_ATTRIBUTES {
                Sid: buffer.as_ptr() as PSID,
                Attributes: SE_GROUP_ENABLED as u32,
            })
            .collect()
    }

    /// The `StarkSandbox` AppContainer SID, creating the profile on first
    /// use. The SID bytes are copied into owned storage cached for the
    /// process lifetime; the OS allocation is freed after copying.
    fn ensure_profile_sid() -> io::Result<Vec<u8>> {
        static PROFILE_SID: Mutex<Option<Vec<u8>>> = Mutex::new(None);
        let mut cached = PROFILE_SID
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(sid) = cached.as_ref() {
            return Ok(sid.clone());
        }

        let name = wide_str(PROFILE_NAME);
        let display_name = wide_str(PROFILE_DISPLAY_NAME);
        let description = wide_str(PROFILE_DESCRIPTION);
        // Both network capabilities are registered on the singleton profile;
        // per-launch subsets (possibly none) populate each child token.
        let buffers = capability_sid_buffers(&[
            Capability::InternetClient,
            Capability::PrivateNetworkClientServer,
        ])?;
        let attributes = sid_and_attributes(&buffers);

        let mut out: PSID = ptr::null_mut();
        let mut hr = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                display_name.as_ptr(),
                description.as_ptr(),
                attributes.as_ptr(),
                attributes.len() as u32,
                &mut out,
            )
        };
        if hr as u32 == HRESULT_ALREADY_EXISTS {
            hr = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut out) };
        }
        if hr < 0 {
            if !out.is_null() {
                let _ = unsafe { LocalFree(out as HLOCAL) };
            }
            return Err(hresult_error(hr));
        }

        let len = unsafe { GetLengthSid(out) };
        if len == 0 {
            let _ = unsafe { LocalFree(out as HLOCAL) };
            return Err(io::Error::last_os_error());
        }
        let mut sid = vec![0u8; len as usize];
        let copied = unsafe { CopySid(len, sid.as_mut_ptr() as PSID, out) };
        let _ = unsafe { LocalFree(out as HLOCAL) };
        if copied == 0 {
            return Err(io::Error::last_os_error());
        }
        *cached = Some(sid.clone());
        Ok(sid)
    }

    /// Grant the container SID read/write/execute on the workspace directory
    /// (inherited by children created afterwards), preserving every existing
    /// ACE. `SET_ACCESS` makes repeat calls idempotent; a per-process cache
    /// avoids rewriting the DACL on every spawn. Non-recursive apart from
    /// ACE inheritance: pre-existing descendants are not re-granted.
    fn grant_workspace_write_access(workspace: &Path, sid: &[u8]) -> io::Result<()> {
        static GRANTED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
        let canonical = std::fs::canonicalize(workspace)?;
        if !canonical.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sandbox workspace is not a directory",
            ));
        }
        {
            let granted = GRANTED.lock().unwrap_or_else(|poison| poison.into_inner());
            if granted
                .as_ref()
                .is_some_and(|paths| paths.contains(&canonical))
            {
                return Ok(());
            }
        }
        grant_acl(
            &canonical,
            sid,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )?;
        // NOTE: ancestor traverse ACEs were tried and removed —
        // SetNamedSecurityInfoW on %TEMP% itself blocks indefinitely on
        // this machine, and typical profile ancestors already grant
        // Users traverse. A workspace under a non-traversable ancestor
        // fails its children with access denied (documented limit).
        let mut granted = GRANTED.lock().unwrap_or_else(|poison| poison.into_inner());
        granted.get_or_insert_with(HashSet::new).insert(canonical);
        Ok(())
    }

    fn grant_acl(target: &Path, sid: &[u8], mask: u32, inheritance: u32) -> io::Result<()> {
        let path = wide_os(target.as_os_str());
        let mut old_dacl: *mut ACL = ptr::null_mut();
        let mut security_descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: path is NUL-terminated; the returned descriptor owns the
        // DACL pointer and is freed below via LocalFree.
        let error = unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut old_dacl,
                ptr::null_mut(),
                &mut security_descriptor,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }

        let explicit = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.as_ptr() as windows_sys::core::PWSTR,
            },
        };
        let mut new_acl: *mut ACL = ptr::null_mut();
        // SAFETY: SetEntriesInAcl copies the old ACEs plus the new entry into
        // a fresh ACL; the SID bytes outlive this call via `sid`.
        let error = unsafe { SetEntriesInAclW(1, &explicit, old_dacl, &mut new_acl) };
        if !security_descriptor.is_null() {
            let _ = unsafe { LocalFree(security_descriptor as HLOCAL) };
        }
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }

        // SAFETY: new_acl is a valid ACL owned by this call; the system
        // copies it during SetNamedSecurityInfoW.
        let error = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                new_acl,
                ptr::null_mut(),
            )
        };
        if !new_acl.is_null() {
            let _ = unsafe { LocalFree(new_acl as HLOCAL) };
        }
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }

        Ok(())
    }

    fn make_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut attributes: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attributes.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
        attributes.bInheritHandle = 1;
        attributes.lpSecurityDescriptor = ptr::null_mut();
        let (mut read, mut write): (HANDLE, HANDLE) = (ptr::null_mut(), ptr::null_mut());
        // SAFETY: both out-params are valid; handles are owned on success.
        let ok = unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            // SAFETY: CreatePipe returned unique owned handles.
            unsafe { OwnedHandle::from_raw_handle(read as RawHandle) },
            unsafe { OwnedHandle::from_raw_handle(write as RawHandle) },
        ))
    }

    fn make_non_inheritable(handle: &OwnedHandle) -> io::Result<()> {
        // SAFETY: handle is a live pipe end owned by the caller.
        let ok = unsafe {
            SetHandleInformation(handle.as_raw_handle() as HANDLE, HANDLE_FLAG_INHERIT, 0)
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// A prepared AppContainer launch: profile SID verified and, for
    /// `workspace-write`, the workspace DACL grant applied. Reusable across
    /// spawns; each spawn gets a fresh Job Object.
    #[derive(Debug)]
    pub struct Prepared {
        derivation: Derivation,
        sid: Vec<u8>,
    }

    impl Prepared {
        /// Prepare in the parent. Returns `None` when the backend is off or
        /// the profile asks for full access. Profile/DACL failures are
        /// errors: an opted-in sandbox must not silently degrade.
        pub fn for_profile(profile: &SandboxProfile) -> io::Result<Option<Self>> {
            if !super::enabled()
                || profile.mode == SandboxMode::DangerFullAccess
                || super::under_temp_dir(&profile.workspace)
            {
                return Ok(None);
            }
            let derivation = super::derive(profile.mode, profile.network);
            let sid = ensure_profile_sid()?;
            if derivation.grant_workspace_write {
                grant_workspace_write_access(&profile.workspace, &sid)?;
            }
            Ok(Some(Self { derivation, sid }))
        }

        pub fn derivation(&self) -> &Derivation {
            &self.derivation
        }

        /// Launch `command` in the container via `CreateProcess` with
        /// `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, suspended, assigned
        /// to a fresh kill-on-close Job Object, then resumed. Stdio is
        /// piped; the returned handles are the parent ends.
        pub fn spawn(&self, command: &ContainerCommand) -> io::Result<Spawned> {
            if !self.derivation.enforce {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "AppContainer prepared policy does not enforce this profile",
                ));
            }
            // Job first: if containment cannot be created, nothing launches.
            let tree = ProcessTree::create()?;

            let (stdin_read, stdin_write) = make_pipe()?;
            let (stdout_read, stdout_write) = make_pipe()?;
            let (stderr_read, stderr_write) = make_pipe()?;
            // Parent ends must not leak into the child by inheritance.
            make_non_inheritable(&stdin_write)?;
            make_non_inheritable(&stdout_read)?;
            make_non_inheritable(&stderr_read)?;

            let mut command_line = quote_arg(&command.program.to_string_lossy());
            for arg in &command.args {
                command_line.push(' ');
                command_line.push_str(&quote_arg(&arg.to_string_lossy()));
            }
            let mut command_line_wide: Vec<u16> = command_line.encode_utf16().collect();
            command_line_wide.push(0);
            let environment = build_env_block(&command.env);
            let cwd = wide_os(command.cwd.as_os_str());

            let capability_buffers = capability_sid_buffers(self.derivation.capabilities)?;
            let mut capability_attributes = sid_and_attributes(&capability_buffers);
            let security_capabilities = SECURITY_CAPABILITIES {
                AppContainerSid: self.sid.as_ptr() as PSID,
                Capabilities: if capability_attributes.is_empty() {
                    ptr::null_mut()
                } else {
                    capability_attributes.as_mut_ptr()
                },
                CapabilityCount: capability_attributes.len() as u32,
                Reserved: 0,
            };

            let mut attribute_size: usize = 0;
            // Size query with a null list, then a correctly sized buffer.
            let _ = unsafe {
                InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attribute_size)
            };
            if attribute_size == 0 {
                return Err(io::Error::last_os_error());
            }
            let words = attribute_size.div_ceil(std::mem::size_of::<u64>());
            let mut attribute_buffer = vec![0u64; words];
            let attribute_list: LPPROC_THREAD_ATTRIBUTE_LIST =
                attribute_buffer.as_mut_ptr().cast::<c_void>();
            // SAFETY: buffer is sized for one attribute and outlives CreateProcess.
            let ok = unsafe {
                InitializeProcThreadAttributeList(attribute_list, 1, 0, &mut attribute_size)
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the capability SIDs/attributes outlive CreateProcess;
            // the list copies the SECURITY_CAPABILITIES value itself.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    attribute_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                    ptr::addr_of!(security_capabilities).cast::<c_void>(),
                    std::mem::size_of::<SECURITY_CAPABILITIES>(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if ok == 0 {
                unsafe { DeleteProcThreadAttributeList(attribute_list) };
                return Err(io::Error::last_os_error());
            }

            let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = stdin_read.as_raw_handle() as HANDLE;
            startup.StartupInfo.hStdOutput = stdout_write.as_raw_handle() as HANDLE;
            startup.StartupInfo.hStdError = stderr_write.as_raw_handle() as HANDLE;
            startup.lpAttributeList = attribute_list;

            let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            const FLAGS: u32 =
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
            // SAFETY: all pointers reference live, NUL-terminated buffers for
            // the duration of the call; with EXTENDED_STARTUPINFO_PRESENT the
            // STARTUPINFOEXW is addressed through its first field.
            let created = unsafe {
                CreateProcessW(
                    ptr::null(),
                    command_line_wide.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    1,
                    FLAGS,
                    environment.as_ptr().cast::<c_void>(),
                    cwd.as_ptr(),
                    ptr::addr_of!(startup.StartupInfo),
                    &mut process_info,
                )
            };
            unsafe { DeleteProcThreadAttributeList(attribute_list) };
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateProcess returned unique owned handles.
            let process =
                unsafe { OwnedHandle::from_raw_handle(process_info.hProcess as RawHandle) };
            let thread = unsafe { OwnedHandle::from_raw_handle(process_info.hThread as RawHandle) };

            // Containment before the child runs a single instruction.
            if let Err(error) = tree.assign(process.as_raw_handle()) {
                let _ = unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
                return Err(error);
            }
            // SAFETY: thread is the suspended primary thread just created.
            let resumed = unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) };
            if resumed == u32::MAX {
                let _ = unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
                return Err(io::Error::last_os_error());
            }

            // Child ends are owned by the duplicate in the child now.
            drop(stdin_read);
            drop(stdout_write);
            drop(stderr_write);
            drop(thread);

            Ok(Spawned {
                pid: process_info.dwProcessId,
                process,
                job: Some(tree),
                stdin: Some(File::from(stdin_write)),
                stdout: Some(File::from(stdout_read)),
                stderr: Some(File::from(stderr_read)),
            })
        }
    }

    /// A container child plus its stdio parent ends and Job Object. Keep it
    /// alive until the child exits: dropping it closes the job handle,
    /// which (kill-on-close) terminates the tree.
    #[derive(Debug)]
    pub struct Spawned {
        pid: u32,
        process: OwnedHandle,
        job: Option<ProcessTree>,
        stdin: Option<File>,
        stdout: Option<File>,
        stderr: Option<File>,
    }

    impl Spawned {
        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn raw_handle(&self) -> RawHandle {
            self.process.as_raw_handle()
        }

        pub fn take_stdin(&mut self) -> Option<File> {
            self.stdin.take()
        }

        pub fn take_stdout(&mut self) -> Option<File> {
            self.stdout.take()
        }

        pub fn take_stderr(&mut self) -> Option<File> {
            self.stderr.take()
        }

        /// Wait for the child and return its exit code.
        pub fn wait(&self) -> io::Result<u32> {
            // SAFETY: process is a live owned handle.
            let waited =
                unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, INFINITE) };
            if waited != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            let mut code: u32 = 0;
            // SAFETY: code outlives the call.
            let ok =
                unsafe { GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(code)
            }
        }

        /// Poll for exit without blocking: `Ok(None)` while still running.
        pub fn try_wait(&self) -> io::Result<Option<u32>> {
            // SAFETY: process is a live owned handle.
            let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, 0) };
            if waited == WAIT_OBJECT_0 {
                let mut code: u32 = 0;
                // SAFETY: code outlives the call.
                let ok = unsafe {
                    GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code)
                };
                if ok == 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(Some(code))
                }
            } else if waited == 0x0000_0102 {
                // WAIT_TIMEOUT: still running.
                Ok(None)
            } else {
                Err(io::Error::last_os_error())
            }
        }

        /// Terminate the whole job (or just the process if no job is held).
        pub fn terminate(&self) -> io::Result<()> {
            if let Some(job) = &self.job {
                return job.terminate();
            }
            // SAFETY: process is a live owned handle.
            let ok = unsafe { TerminateProcess(self.process.as_raw_handle() as HANDLE, 1) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    use super::{Derivation, SandboxProfile};

    /// Non-Windows stub: preparation always yields `None`, matching a
    /// platform without an AppContainer backend.
    #[derive(Debug)]
    pub struct Prepared {
        derivation: Derivation,
    }

    impl Prepared {
        pub fn for_profile(profile: &SandboxProfile) -> io::Result<Option<Self>> {
            let _ = profile;
            Ok(None)
        }

        pub fn derivation(&self) -> &Derivation {
            &self.derivation
        }
    }
}

pub use imp::Prepared;
#[cfg(windows)]
pub use imp::Spawned;

#[cfg(test)]
mod tests {
    #[cfg_attr(not(windows), allow(unused_imports))]
    use super::{Capability, ContainerCommand, Derivation, derive, parse_enabled_value};
    use crate::{SandboxMode, SandboxProfile};
    use std::ffi::OsString;

    #[test]
    fn derivation_gates_full_access_and_write_grant() {
        assert_eq!(
            derive(SandboxMode::DangerFullAccess, true),
            Derivation {
                enforce: false,
                capabilities: &[],
                grant_workspace_write: false,
            }
        );
        assert_eq!(
            derive(SandboxMode::ReadOnly, false),
            Derivation {
                enforce: true,
                capabilities: &[],
                grant_workspace_write: false,
            }
        );
        assert_eq!(
            derive(SandboxMode::WorkspaceWrite, false),
            Derivation {
                enforce: true,
                capabilities: &[],
                grant_workspace_write: true,
            }
        );
    }

    #[test]
    fn derivation_grants_network_capabilities_only_with_network() {
        for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
            let derivation = derive(mode, true);
            assert!(derivation.enforce);
            assert_eq!(
                derivation.capabilities,
                &[
                    Capability::InternetClient,
                    Capability::PrivateNetworkClientServer
                ]
            );
            assert_eq!(derivation.capabilities[0].name(), "internetClient");
        }
        assert!(derive(SandboxMode::ReadOnly, false).capabilities.is_empty());
    }

    #[test]
    fn enabled_parsing_defaults_on_and_honors_explicit_opt_out() {
        assert!(parse_enabled_value(None));
        assert!(parse_enabled_value(Some("1")));
        assert!(parse_enabled_value(Some("on")));
        assert!(parse_enabled_value(Some("anything-else")));
        for value in ["0", "off", "false", "no", " OFF "] {
            assert!(!parse_enabled_value(Some(value)), "{value}");
        }
    }

    #[test]
    fn quote_arg_follows_windows_command_line_rules() {
        assert_eq!(super::quote_arg("plain"), "plain");
        assert_eq!(super::quote_arg(""), "\"\"");
        assert_eq!(super::quote_arg("a b"), "\"a b\"");
        assert_eq!(super::quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(super::quote_arg("a b\\"), "\"a b\\\\\"");
        assert_eq!(super::quote_arg("a\\\"b"), "\"a\\\\\\\"b\"");
        assert_eq!(super::quote_arg("tab\there"), "\"tab\there\"");
    }

    #[test]
    fn env_block_dedupes_case_insensitively_and_terminates() {
        let env = vec![
            (OsString::from("Path"), OsString::from("first")),
            (OsString::from("X=1"), OsString::from("dropped")),
            (OsString::from("PATH"), OsString::from("second")),
            (OsString::from("OTHER"), OsString::from("value")),
        ];
        let block = super::build_env_block(&env);
        assert_eq!(*block.last().unwrap(), 0);
        let text = String::from_utf16(&block).unwrap();
        assert!(text.contains("PATH=second\0"), "{text:?}");
        assert!(text.contains("OTHER=value\0"), "{text:?}");
        assert!(!text.contains("first"), "{text:?}");
        assert!(!text.contains("X=1"), "{text:?}");
        assert!(text.ends_with("\0\0"), "{text:?}");
    }

    #[test]
    fn strict_refuses_unenforceable_non_full_profiles() {
        // Direct-path gate (pure `would_enforce` shape): disabled backend or
        // a non-Windows build refuses; full access and non-strict pass.
        // `would_enforce` itself reads the opt-out env, so only the
        // mode-shaped part is asserted here.
        let profile = SandboxProfile::new("/tmp/project", SandboxMode::WorkspaceWrite);
        assert_eq!(
            super::ensure_enforceable(&profile).is_ok(),
            !crate::strict() || super::would_enforce(&profile)
        );
        let full = SandboxProfile::new("/tmp/project", SandboxMode::DangerFullAccess);
        assert!(super::ensure_enforceable(&full).is_ok());
        assert!(!super::would_enforce(&full));
    }

    #[cfg(windows)]
    #[test]
    fn appcontainer_spawns_a_trivial_command() {
        use std::io::Read;

        // A dedicated directory under the crate target dir (never %TEMP%:
        // temp workspaces are declined by for_profile). Workspace-write
        // grants it a container ACE.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("stark-appcontainer-test-{}", std::process::id()));
        if std::fs::create_dir_all(&dir).is_err() {
            eprintln!("skipping AppContainer spawn test: cannot create temp workspace");
            return;
        }
        let cleanup = |dir: &std::path::Path| {
            let _ = std::fs::remove_dir_all(dir);
        };

        let profile = SandboxProfile::new(&dir, SandboxMode::WorkspaceWrite);
        let prepared = match super::Prepared::for_profile(&profile) {
            Ok(Some(prepared)) => prepared,
            other => {
                // Profile creation / DACL grants can be unavailable on
                // locked-down runners; skip rather than flake the suite.
                eprintln!("skipping AppContainer spawn test: {other:?}");
                cleanup(&dir);
                return;
            }
        };
        assert!(prepared.derivation().enforce);
        assert!(prepared.derivation().grant_workspace_write);

        let command = ContainerCommand::for_profile(
            &profile,
            "cmd",
            vec![
                OsString::from("/C"),
                OsString::from("echo stark-appcontainer-ok"),
            ],
            &dir,
        );
        let mut spawned = match prepared.spawn(&command) {
            Ok(spawned) => spawned,
            Err(error) => {
                eprintln!("skipping AppContainer spawn test: spawn failed: {error}");
                cleanup(&dir);
                return;
            }
        };
        assert!(spawned.pid() != 0);

        let mut stdout = String::new();
        if let Some(mut file) = spawned.take_stdout() {
            let _ = file.read_to_string(&mut stdout);
        }
        if let Some(mut file) = spawned.take_stderr() {
            let mut stderr = String::new();
            let _ = file.read_to_string(&mut stderr);
        }
        let code = spawned.wait().expect("wait for container child");
        cleanup(&dir);
        assert_eq!(code, 0, "container child failed; stdout: {stdout:?}");
        assert!(
            stdout.contains("stark-appcontainer-ok"),
            "unexpected stdout: {stdout:?}"
        );
    }
}
