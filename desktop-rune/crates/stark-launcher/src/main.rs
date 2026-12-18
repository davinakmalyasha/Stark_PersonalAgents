//! Stable Stark Rune launcher/supervisor.
//!
//! Layout (`.exe` suffix on Windows only), one flat install root replaced
//! wholesale by the shared `rune-update` supervisor on update:
//! ```text
//! StarkRune.exe        this launcher (the product exe)
//! stark-rune           the UI
//! stark-server         the backend (owned here, kill-on-close job object)
//! install.json         rune-update ownership receipt
//! models/              shared voice models
//! ```
//! The launcher starts the server and UI from the root, stops the server when
//! the UI exits, and exits with it. Self-update staging, verification, the
//! `--apply-update` swap, relaunch, and rollback are owned by the pinned
//! `rune-update` crate through `stark-updater` (byte-identical to upstream);
//! this binary only dispatches `--apply-update` early, prints the staged
//! `--version` banner, and writes the supervisor's ready receipt once the UI
//! is up (the supervisor polls this process, the UI is its child).
//!
//! This is a GUI-subsystem binary: launching the shortcut must not open a
//! terminal. `--version` attaches to the parent console only when someone
//! asks for it from a terminal.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 8124;

/// This build's version string as the release workflow stamps it.
fn build_version() -> &'static str {
    match option_env!("STARK_RUNE_VERSION") {
        Some(v) if !v.is_empty() => v,
        _ => env!("CARGO_PKG_VERSION"),
    }
}

fn build_channel() -> &'static str {
    match option_env!("STARK_RUNE_BUILD_CHANNEL") {
        Some(ch) if !ch.is_empty() => ch,
        _ => "local",
    }
}

/// The `--version` banner staged-bundle verification expects:
/// `stark-rune <version> (<channel>)`.
fn version_banner() -> String {
    format!("stark-rune {} ({})", build_version(), build_channel())
}

fn main() {
    // Before anything else: an `--apply-update` helper exits here before any
    // runtime init (upstream `updater::apply::run_if_asked`).
    #[cfg(windows)]
    stark_updater::apply::run_if_asked_with(data_dir_for_apply, product);
    #[cfg(target_os = "macos")]
    stark_updater::apply::run_if_asked_with(data_dir_for_apply);
    #[cfg(target_os = "linux")]
    stark_updater::apply::run_if_asked_with(data_dir_for_apply);

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "--version") {
        // GUI-subsystem binaries have no console of their own. Attach only
        // when a terminal asks for the version; a shortcut launch never does.
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        println!("{}", version_banner());
        return;
    }
    if let Some(pos) = args.iter().position(|arg| arg == "--version-file") {
        if let Some(path) = args.get(pos + 1) {
            let _ = std::fs::write(path, format!("{}\n", version_banner()));
        }
        return;
    }
    let root = install_root();
    let background = args.iter().any(|arg| arg == "--background");
    let _ = std::fs::create_dir_all(root.join("runtime"));
    #[cfg(windows)]
    let _guard = match single_instance() {
        Some(guard) => guard,
        None => {
            log(
                &root,
                "another launcher is already running; asking it to open",
            );
            if signal_open() {
                return;
            }
            fatal_dialog(
                "Stark Rune is already running. Use the Stark icon in the system tray to open it.",
            );
            return;
        }
    };
    if let Err(error) = supervise(&root, background) {
        log(&root, &format!("fatal: {error}"));
        // A supervisor-launched replacement that failed its readiness check
        // must exit promptly so the supervisor can roll back; a modal dialog
        // here would stall that handoff.
        if ready_dir().is_none() {
            fatal_dialog(&format!("Stark Rune could not start.\n\n{error}"));
        }
        std::process::exit(1);
    }
}

fn product() -> stark_updater::windows::Product {
    stark_updater::windows::Product::current(build_version())
}

fn data_dir_for_apply() -> Option<PathBuf> {
    Some(data_root(&install_root()))
}

fn install_root() -> PathBuf {
    if let Ok(raw) = std::env::var("STARK_INSTALL_ROOT") {
        let path = PathBuf::from(raw.trim());
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    let exe = std::env::current_exe().ok();
    #[cfg(target_os = "macos")]
    if let Some(root) = exe
        .as_ref()
        .and_then(|exe| exe.parent())
        .filter(|macos| macos.ends_with("Contents/MacOS"))
        .and_then(|macos| macos.parent())
        .map(|contents| contents.join("Resources"))
        .filter(|resources| resources.join(binary("stark-rune")).is_file())
    {
        return root;
    }
    exe.and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `stark-rune` on Unix, `stark-rune.exe` on Windows.
fn binary(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

/// The flat layout must carry both binaries beside the launcher.
fn validate_layout(root: &Path) -> Result<(), String> {
    for stem in ["stark-rune", "stark-server"] {
        let path = root.join(binary(stem));
        if !path.is_file() {
            return Err(format!("{} is missing", path.display()));
        }
    }
    Ok(())
}

fn supervise(root: &Path, background: bool) -> Result<(), String> {
    validate_layout(root)?;
    let version = build_version();
    log(root, &format!("starting {version}"));
    let mut server = start_server(root, root, version)?;
    let mut ui = start_ui(root, root, background)?;
    if let Err(error) = wait_for_ui_ready(&mut ui) {
        stop_server(&mut server);
        return Err(error);
    }
    let started = Instant::now();
    let status = ui.wait().map_err(|error| format!("wait for UI: {error}"))?;
    stop_server(&mut server);
    let elapsed = started.elapsed();
    log(
        root,
        &format!("UI exited ({status:?}) after {:.1}s", elapsed.as_secs_f32()),
    );
    if status.success() {
        Ok(())
    } else {
        Err(format!("UI exited with {status}"))
    }
}

/// The supervisor's per-launch readiness directory, when this launch was
/// spawned by the `--apply-update` supervisor.
fn ready_dir() -> Option<PathBuf> {
    let dir = std::env::var("RUNE_READY_DIR").ok()?;
    let dir = dir.trim();
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

fn has_receipt_for_pid(dir: &Path, pid: u32) -> bool {
    let suffix = format!(".{pid}");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        !name.starts_with('.') && name.ends_with(&suffix) && entry.path().is_file()
    })
}

/// Relay readiness to the supervisor: wait until the UI child writes its own
/// Rune readiness receipt (first presented frame), then write ours for this
/// launcher pid (the pid the supervisor polls).
///
/// DIVERGES FROM vendor/opencode: upstream's app process is the supervised
/// process and writes the receipt the supervisor polls itself. Stark's
/// supervised exe is this launcher and the UI is its child, so readiness is
/// relayed only after the UI actually presents — a build that crashes before
/// its first frame still fails the supervisor's readiness wait and rolls
/// back, instead of passing on a receipt written at spawn.
fn wait_for_ui_ready(ui: &mut Child) -> Result<(), String> {
    let Some(dir) = ready_dir() else {
        return Ok(());
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if has_receipt_for_pid(&dir, ui.id()) {
            write_ready_receipt_at(&dir, std::process::id());
            return Ok(());
        }
        match ui.try_wait() {
            Ok(Some(status)) if status.success() => {
                // Closed again before the receipt scan: the launch itself
                // succeeded, so signal ready and let supervise report exit.
                write_ready_receipt_at(&dir, std::process::id());
                return Ok(());
            }
            Ok(Some(status)) => {
                return Err(format!("UI exited with {status} before signaling ready"));
            }
            Ok(None) => {}
            Err(error) => return Err(format!("waiting for UI: {error}")),
        }
        if Instant::now() >= deadline {
            let _ = ui.kill();
            let _ = ui.wait();
            return Err("UI did not signal ready within 25s".to_string());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn write_ready_receipt_at(dir: &Path, pid: u32) {
    if std::fs::create_dir_all(dir).is_ok() {
        let _ = std::fs::write(
            dir.join(format!("com.stark.rune.{pid}")),
            b"{\"ready\":true}\n",
        );
    }
}

fn start_ui(root: &Path, version_dir: &Path, background: bool) -> Result<Child, String> {
    let exe = version_dir.join(binary("stark-rune"));
    let data = data_root(root);
    let mut command = Command::new(&exe);
    command
        .current_dir(version_dir)
        .env("STARK_INSTALL_ROOT", root)
        .env("STARK_PORT", DEFAULT_PORT.to_string())
        .env("STARK_API_PORT", DEFAULT_PORT.to_string())
        .env("STARK_HARNESS_ROOT", &data)
        .env("STARK_BACKGROUND", if background { "1" } else { "0" })
        .env("STARK_LAUNCHER_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let models = root.join("models");
    if models.is_dir() {
        command.env("STARK_MODELS_DIR", &models);
    }
    hidden(&mut command);
    command
        .spawn()
        .map_err(|error| format!("start {}: {error}", exe.display()))
}

struct Server {
    child: Child,
    #[cfg(windows)]
    job: Option<windows_sys::Win32::Foundation::HANDLE>,
}

fn start_server(root: &Path, version_dir: &Path, version: &str) -> Result<Option<Server>, String> {
    let exe = version_dir.join(binary("stark-server"));
    if !exe.is_file() {
        log(
            root,
            &format!(
                "no {} in this install; UI will run alone",
                binary("stark-server")
            ),
        );
        return Ok(None);
    }
    if let Some(health) = api_health(DEFAULT_PORT) {
        if health_matches(&health, version) {
            log(
                root,
                &format!("port {DEFAULT_PORT} already runs {version}; reusing it"),
            );
            return Ok(None);
        }
        let running = health
            .get("app_version")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("an unknown build");
        return Err(format!(
            "port {DEFAULT_PORT} is held by {running}, not {version}. Close the development backend and start Stark Rune again."
        ));
    }
    let data = data_root(root);
    std::fs::create_dir_all(&data)
        .map_err(|error| format!("create data root {}: {error}", data.display()))?;
    let mut command = Command::new(&exe);
    command
        .current_dir(version_dir)
        .env("STARK_PORT", DEFAULT_PORT.to_string())
        .env("STARK_APP_VERSION", version)
        .env("STARK_HARNESS_ROOT", &data)
        .env("HARNESS_ROOT", &data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let models = root.join("models");
    if models.is_dir() {
        command.env("STARK_MODELS_DIR", &models);
    }
    hidden(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("start {}: {error}", exe.display()))?;
    #[cfg(windows)]
    let job = job_for(&child);
    wait_healthy(root, DEFAULT_PORT, Duration::from_secs(15));
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!(
            "the bundled backend exited during startup ({status})"
        ));
    }
    Ok(Some(Server {
        child,
        #[cfg(windows)]
        job,
    }))
}

fn stop_server(server: &mut Option<Server>) {
    if let Some(mut server) = server.take() {
        let _ = server.child.kill();
        let _ = server.child.wait();
        #[cfg(windows)]
        if let Some(job) = server.job.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(job);
            }
        }
    }
}

fn data_root(root: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("STARK_HARNESS_ROOT") {
        let path = PathBuf::from(raw.trim());
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("StarkRune").join("data");
    }
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("StarkRune")
            .join("data");
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            let path = PathBuf::from(xdg.trim());
            if !path.as_os_str().is_empty() {
                return path.join("StarkRune").join("data");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let path = PathBuf::from(home.trim());
            if !path.as_os_str().is_empty() {
                return path
                    .join(".local")
                    .join("share")
                    .join("StarkRune")
                    .join("data");
            }
        }
    }
    root.join("data")
}

fn api_health(port: u16) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let address = format!("127.0.0.1:{port}");
    let mut stream =
        TcpStream::connect_timeout(&address.parse().ok()?, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
    stream
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    serde_json::from_str(body.trim()).ok()
}

/// A healthy port belongs to this install only when it reports the same app
/// version. This stops an installed build from silently reusing a development
/// backend with different data and code.
fn health_matches(health: &serde_json::Value, version: &str) -> bool {
    health.get("ok").and_then(|value| value.as_bool()) == Some(true)
        && health.get("app_version").and_then(|value| value.as_str()) == Some(version)
}

fn wait_healthy(root: &Path, port: u16, timeout: Duration) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if api_health(port).is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    log(root, "backend did not become healthy before the UI started");
}

fn hidden(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn fatal_dialog(message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let title: Vec<u16> = "Stark Rune\0".encode_utf16().collect();
        let text: Vec<u16> = format!("{message}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("{message}");
}

fn log(root: &Path, message: &str) {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("runtime").join("launcher.log"))
    {
        let _ = writeln!(file, "{millis} {message}");
    }
}

#[cfg(windows)]
fn job_for(child: &Child) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Some(job);
        }
        let _ = AssignProcessToJobObject(job, child.as_raw_handle() as _);
        Some(job)
    }
}

#[cfg(windows)]
struct InstanceGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            if !self.0.is_null() {
                CloseHandle(self.0);
            }
        }
    }
}

/// Wake the running UI's reopen listener. The UI owns window visibility, so
/// this is a named event instead of an external `ShowWindow`.
#[cfg(windows)]
fn signal_open() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let name: Vec<u16> = r"Local\StarkRuneOpen"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    for _ in 0..20 {
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if !event.is_null() {
            let signaled = unsafe { SetEvent(event) } != 0;
            unsafe { CloseHandle(event) };
            if signaled {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[cfg(windows)]
fn single_instance() -> Option<InstanceGuard> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Local\\StarkRuneLauncher\0".encode_utf16().collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            if !handle.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
            None
        } else {
            Some(InstanceGuard(handle))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "stark-launcher-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn receipt_detection_matches_only_the_ui_pid_suffix() {
        let root = root("receipt-detect");
        let dir = root.join("ready");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_receipt_for_pid(&dir, 4242));
        std::fs::write(dir.join(".hidden.4242"), b"x").unwrap();
        assert!(
            !has_receipt_for_pid(&dir, 4242),
            "dotfiles are not receipts"
        );
        std::fs::write(dir.join("stark-rune.exe.4242"), b"x").unwrap();
        assert!(has_receipt_for_pid(&dir, 4242));
        assert!(!has_receipt_for_pid(&dir, 4243));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ready_receipt_is_named_for_the_supervised_pid() {
        let root = root("receipt");
        let dir = root.join("ready");
        write_ready_receipt_at(&dir, 4242);
        assert!(dir.join("com.stark.rune.4242").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn layout_requires_both_binaries_beside_the_launcher() {
        let root = root("layout");
        assert!(validate_layout(&root).is_err());
        std::fs::write(root.join(binary("stark-rune")), b"x").unwrap();
        assert!(validate_layout(&root).is_err());
        std::fs::write(root.join(binary("stark-server")), b"x").unwrap();
        assert!(validate_layout(&root).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn banner_matches_the_supervisor_format() {
        let banner = version_banner();
        assert!(banner.starts_with("stark-rune "));
        assert!(banner.contains(&format!(" ({})", build_channel())));
        assert!(banner.contains(build_version()));
    }
}
