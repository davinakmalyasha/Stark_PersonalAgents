//! Host glue for the byte-identical upstream updater (`crates/stark-updater`, a
//! mirror of `vendor/opencode/packages/desktop/features/updater` over the pinned
//! `rune-update` crate).
//!
//! This module replaces the old hand-rolled minisign/zip updater. It supplies the
//! host wiring upstream gets from `apps/desktop` + the `updater` plugin: build
//! identity/provenance, updates directory, quit consent through the shell's
//! `AppHandle`, the file-backed `plugin.updater` KV port, auto-check /
//! install-on-quit / release-notes preferences, the manual-check progress-toast
//! state machine (`Watch`, mirroring upstream `updater_progress.rs`), the
//! installed-notice dedupe machine, and the app-menu item states.
//!
//! DIVERGES FROM vendor/opencode (apps/desktop surfaces/updater.rs + plugins/updater):
//! Stark has no Psychoscript plugin host, so the plugin's window/app halves are
//! reimplemented natively here with the same store keys, defaults, phases, and
//! strings (English, with "Stark" for "OpenCode"). The wasm build has no native
//! updater, exactly like upstream's compiled-out native crate.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::shell::ShellState;

/// Host-agnostic snapshot of the updater's state (mirrors
/// `stark_updater::StateView`; kept local so the wasm build, where the native
/// adapter is compiled out, shares the same settings surface).
#[derive(Clone, Debug, PartialEq)]
pub struct StateSnapshot {
    pub phase: &'static str,
    pub version: Option<String>,
    pub progress: Option<f64>,
    pub error: Option<String>,
    pub stage: Option<String>,
    pub downloaded: u64,
    pub total: u64,
    pub staging_version: Option<String>,
    pub supports_install_on_quit: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&stark_updater::StateView> for StateSnapshot {
    fn from(view: &stark_updater::StateView) -> Self {
        Self {
            phase: view.phase,
            version: view.version.clone(),
            progress: view.progress,
            error: view.error.clone(),
            stage: view.stage.map(|step| step.as_str().to_owned()),
            downloaded: view.bytes_downloaded.unwrap_or(0),
            total: view.total_bytes.unwrap_or(0),
            staging_version: view.staging_version.clone(),
            supports_install_on_quit: view.supports_install_on_quit,
        }
    }
}

// ---------------------------------------------------------------------------
// Build identity (upstream `surfaces/updater.rs` build_channel/build_version)
// ---------------------------------------------------------------------------

pub fn build_channel() -> &'static str {
    match option_env!("STARK_RUNE_BUILD_CHANNEL") {
        Some(ch) if !ch.is_empty() => ch,
        _ => "local",
    }
}

pub fn build_version() -> &'static str {
    match option_env!("STARK_RUNE_VERSION") {
        Some(v) if !v.is_empty() => v,
        _ => env!("CARGO_PKG_VERSION"),
    }
}

pub fn build_commit() -> Option<&'static str> {
    option_env!("STARK_RUNE_COMMIT").filter(|c| !c.is_empty())
}

/// The `--version` banner staged-bundle verification expects:
/// `stark-rune <version> (<channel>)` (upstream prints `opencode-rune ...`).
pub fn version_banner() -> String {
    format!("stark-rune {} ({})", build_version(), build_channel())
}

#[cfg(windows)]
fn product() -> stark_updater::windows::Product {
    stark_updater::windows::Product::from_build(
        None,
        None,
        Some(build_channel()),
        None,
        build_version(),
    )
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// The installed tree root: `STARK_INSTALL_ROOT` (set by the launcher) or the
/// executable's directory when it carries the rune-update `install.json` receipt.
pub fn install_root() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("STARK_INSTALL_ROOT") {
        let path = PathBuf::from(raw.trim());
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    dir.join("install.json").is_file().then_some(dir)
}

fn data_dir() -> Option<PathBuf> {
    crate::prefs::data_root()
}

/// Updates live outside the install root (the supervisor refuses a staging dir
/// inside it): the `.StarkRune-updates` sibling upstream's default uses.
fn updates_dir() -> Option<PathBuf> {
    if let Some(root) = install_root() {
        if let Some(parent) = root.parent() {
            return Some(parent.join(".StarkRune-updates"));
        }
    }
    data_dir().map(|dir| dir.join("updates"))
}

fn rooted() -> bool {
    std::env::var("RUNE_DIRS_ROOT").is_ok_and(|value| !value.trim().is_empty())
}

fn harness_writes() -> bool {
    std::env::args().any(|arg| arg == "--harness-writes")
        || std::env::var("STARK_HARNESS_WRITES").is_ok_and(|v| v == "1")
}

// ---------------------------------------------------------------------------
// Quit consent (upstream `request_update_quit`)
// ---------------------------------------------------------------------------

static APP_HANDLE: OnceLock<Mutex<Option<rune::AppHandle<ShellState>>>> = OnceLock::new();

pub fn set_app_handle(handle: rune::AppHandle<ShellState>) {
    let _ = APP_HANDLE.set(Mutex::new(Some(handle)));
}

fn request_quit(on_decision: Box<dyn FnOnce(bool) + Send>) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = on_decision;
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let handle = APP_HANDLE
            .get()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let Some(handle) = handle else {
            return false;
        };
        handle.request_quit_then(rune::QuitReason::Update, on_decision);
        true
    }
}

// ---------------------------------------------------------------------------
// File-backed `plugin.updater` KV port (upstream registers these callbacks from
// its storage layer; Stark persists one JSON document beside the prefs)
// ---------------------------------------------------------------------------

static KV: OnceLock<Mutex<serde_json::Map<String, serde_json::Value>>> = OnceLock::new();

fn kv_map() -> &'static Mutex<serde_json::Map<String, serde_json::Value>> {
    KV.get_or_init(|| {
        let loaded = kv_path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

fn kv_path() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join(".deep_agents").join("updater-kv.json"))
}

fn kv_save(map: &serde_json::Map<String, serde_json::Value>) {
    let Some(path) = kv_path() else { return };
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(text) = serde_json::to_vec_pretty(&serde_json::Value::Object(map.clone())) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

fn kv_ready() -> bool {
    true
}

fn kv_read(namespace: &str, key: &str) -> Option<serde_json::Value> {
    kv_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(namespace)
        .and_then(|ns| ns.as_object())
        .and_then(|ns| ns.get(key))
        .cloned()
}

fn kv_write(namespace: &str, key: &str, value: &serde_json::Value) {
    let mut map = kv_map().lock().unwrap_or_else(|e| e.into_inner());
    let ns = map
        .entry(namespace.to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(ns) = ns.as_object_mut() {
        ns.insert(key.to_owned(), value.clone());
    }
    kv_save(&map);
}

fn kv_delete(namespace: &str, key: &str) {
    let mut map = kv_map().lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = false;
    if let Some(ns) = map.get_mut(namespace).and_then(|v| v.as_object_mut()) {
        changed = ns.remove(key).is_some();
    }
    if changed {
        kv_save(&map);
    }
}

fn configure_storage() {
    use opencode_platform::storage::StoragePort;
    opencode_platform::storage::configure(StoragePort {
        is_ready: kv_ready,
        attended: kv_ready,
        read_json: kv_read,
        write_json: kv_write,
        delete: kv_delete,
        ..StoragePort::noop()
    });
}

pub fn store_read(key: &str) -> Option<serde_json::Value> {
    opencode_platform::storage::read_json("plugin.updater", key).filter(|v| !v.is_null())
}

pub fn store_write(key: &str, value: serde_json::Value) {
    opencode_platform::storage::write_json("plugin.updater", key, &value);
}

// ---------------------------------------------------------------------------
// Preferences (upstream `plugin.updater` stores; see surfaces/updater.rs sync_*)
// ---------------------------------------------------------------------------

fn bool_pref(value: Option<&serde_json::Value>, fallback: bool) -> bool {
    match value {
        Some(serde_json::Value::Bool(on)) => *on,
        Some(serde_json::Value::Object(obj)) => obj
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(fallback),
        _ => fallback,
    }
}

pub fn auto_check_enabled() -> bool {
    bool_pref(store_read("autoCheck").as_ref(), true)
}

pub fn install_on_quit_enabled() -> bool {
    bool_pref(store_read("installOnQuit").as_ref(), false)
}

pub fn release_notes_enabled() -> bool {
    bool_pref(store_read("releaseNotes").as_ref(), true)
}

pub fn set_auto_check_pref(on: bool) {
    store_write("autoCheck", serde_json::json!({ "enabled": on }));
    #[cfg(not(target_arch = "wasm32"))]
    stark_updater::set_auto_check(on);
}

pub fn set_install_on_quit_pref(on: bool) {
    store_write("installOnQuit", serde_json::json!({ "enabled": on }));
    #[cfg(not(target_arch = "wasm32"))]
    stark_updater::set_install_on_quit(on);
}

pub fn set_release_notes_pref(on: bool) {
    store_write("releaseNotes", serde_json::json!({ "enabled": on }));
}

/// The version whose What's New was last shown or skipped (`seen` store).
pub fn seen_version() -> Option<String> {
    store_read("seen").and_then(|v| {
        v.get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    })
}

pub fn mark_seen(version: &str) {
    store_write("seen", serde_json::json!({ "version": version }));
}

/// Whether this build's What's New is still owed (upstream `needs_whats_new`).
pub fn needs_whats_new() -> bool {
    let version = build_version().trim();
    !version.is_empty() && seen_version().as_deref().map(str::trim) != Some(version)
}

fn sync_prefs() {
    #[cfg(not(target_arch = "wasm32"))]
    {
        stark_updater::set_auto_check(auto_check_enabled());
        stark_updater::set_install_on_quit(install_on_quit_enabled());
    }
}

// ---------------------------------------------------------------------------
// Init / apply (upstream `surfaces/updater.rs` init + apply::run_if_asked)
// ---------------------------------------------------------------------------

/// Registers the KV port and the updater configuration. Call once at startup,
/// before the runtime starts workers (upstream `updater::init`).
pub fn init() {
    configure_storage();
    stark_updater::configure(stark_updater::UpdaterConfig {
        build: stark_updater::BuildInfo {
            channel: build_channel(),
            version: build_version(),
            commit: build_commit(),
            product_name: "Stark Rune",
        },
        updates_dir,
        plain_error: stark_updater::default_plain_error,
        rooted,
        harness_writes,
        request_quit,
        #[cfg(windows)]
        product,
    });
}

/// Out-of-process `--apply-update` dispatch. Call first thing in `main`, before
/// any runtime/storage init; exits the process when asked.
pub fn apply_run_if_asked() {
    #[cfg(windows)]
    stark_updater::apply::run_if_asked_with(data_dir, product);
    #[cfg(target_os = "macos")]
    stark_updater::apply::run_if_asked_with(data_dir);
    #[cfg(target_os = "linux")]
    stark_updater::apply::run_if_asked_with(data_dir);
}

// ---------------------------------------------------------------------------
// Per-window host (upstream `UpdaterHost for App`)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
impl stark_updater::UpdaterHost for ShellState {
    fn updater(&self) -> &stark_updater::Updater {
        &self.updater
    }

    fn updater_mut(&mut self) -> &mut stark_updater::Updater {
        &mut self.updater
    }

    fn app_focused(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Manual-check progress toast (`Watch`, mirroring upstream updater_progress.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub enum Watch {
    #[default]
    Idle,
    Showing {
        ticket: u64,
        toast: u64,
    },
    Background {
        ticket: u64,
    },
}

#[derive(Debug)]
enum WatchEvent {
    Requested,
    Started { ticket: Option<u64>, toast: u64 },
    Shown(u64),
    Changed,
    Closed(u64),
    PillPressed,
    Settled(Option<StateSnapshot>),
    Closing,
}

#[derive(Debug)]
enum WatchEffect {
    None,
    Check,
    Show,
    Update(u64),
    Raise(u64),
    Report {
        toast: Option<u64>,
        view: Option<StateSnapshot>,
    },
    Forget(u64),
}

fn step_watch(state: &mut Watch, event: WatchEvent) -> WatchEffect {
    match (*state, event) {
        (Watch::Idle, WatchEvent::Requested) => WatchEffect::Check,
        (
            Watch::Idle,
            WatchEvent::Started {
                ticket: Some(ticket),
                toast,
            },
        )
        | (Watch::Background { ticket }, WatchEvent::Shown(toast)) => {
            *state = Watch::Showing { ticket, toast };
            WatchEffect::None
        }
        (Watch::Showing { toast, .. }, WatchEvent::Requested) => WatchEffect::Raise(toast),
        (Watch::Showing { toast, .. }, WatchEvent::Changed) => WatchEffect::Update(toast),
        (Watch::Showing { ticket, toast }, WatchEvent::Closed(id)) if id == toast => {
            *state = Watch::Background { ticket };
            WatchEffect::None
        }
        (Watch::Background { .. }, WatchEvent::Requested | WatchEvent::PillPressed) => {
            WatchEffect::Show
        }
        (Watch::Showing { toast, .. }, WatchEvent::Settled(view)) => {
            *state = Watch::Idle;
            WatchEffect::Report {
                toast: Some(toast),
                view,
            }
        }
        (Watch::Idle | Watch::Background { .. }, WatchEvent::Settled(view)) => {
            *state = Watch::Idle;
            WatchEffect::Report { toast: None, view }
        }
        (Watch::Showing { ticket, .. } | Watch::Background { ticket }, WatchEvent::Closing) => {
            *state = Watch::Idle;
            WatchEffect::Forget(ticket)
        }
        _ => WatchEffect::None,
    }
}

thread_local! {
    /// Check answers land here from `check_with` callbacks (same UI thread).
    static SETTLED: RefCell<Option<Option<StateSnapshot>>> =
        const { RefCell::new(None) };
    /// Install answers land here from `install_with` callbacks.
    static INSTALL_RESULT: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
}

#[cfg(not(target_arch = "wasm32"))]
fn dispatch(s: &mut ShellState, event: WatchEvent, tx: Option<&mut rune::Tx>) {
    let mut state = s.update_watch;
    let effect = step_watch(&mut state, event);
    s.update_watch = state;
    match effect {
        WatchEffect::None => {}
        WatchEffect::Check => {
            let ticket = stark_updater::check_with(s, |view| {
                let snapshot = view.as_ref().map(StateSnapshot::from);
                SETTLED.with(|slot| *slot.borrow_mut() = Some(snapshot));
            });
            if ticket.is_some() {
                let toast = show_progress_toast(s);
                dispatch(s, WatchEvent::Started { ticket, toast }, tx);
            }
        }
        WatchEffect::Show => {
            let toast = show_progress_toast(s);
            dispatch(s, WatchEvent::Shown(toast), tx);
        }
        WatchEffect::Update(toast) => {
            if !update_toast_entry(s, toast, progress_entry(s)) {
                dispatch(s, WatchEvent::Closed(toast), tx);
            }
        }
        WatchEffect::Raise(toast) => {
            if !opencode_ui::toast::raise_id(s, toast) {
                dispatch(s, WatchEvent::Closed(toast), None);
                dispatch(s, WatchEvent::Requested, tx);
            }
        }
        WatchEffect::Report { toast, view } => {
            report_result(s, toast, view);
            if let Some(tx) = tx {
                tx.animated();
            }
        }
        WatchEffect::Forget(ticket) => stark_updater::forget_check(s, ticket),
    }
}

/// Ask for an update check because someone asked (Settings, the palette, the
/// pill). The progress toast shows how it goes; asking again raises it.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn check_with_dialog(s: &mut ShellState, _tx: &mut rune::Tx) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if stark_updater::is_suppressed() {
            return;
        }
        s.settings.update.manual = true;
        dispatch(s, WatchEvent::Requested, None);
    }
}

/// The titlebar progress pill was pressed: the check's toast shows again.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn pill_pressed(s: &mut ShellState, tx: &mut rune::Tx) {
    tx.animated();
    #[cfg(not(target_arch = "wasm32"))]
    dispatch(s, WatchEvent::PillPressed, Some(tx));
}

/// Toast `id` left the stack (its ×, Escape, or its time).
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn toast_closed(s: &mut ShellState, id: u64) {
    #[cfg(not(target_arch = "wasm32"))]
    dispatch(s, WatchEvent::Closed(id), None);
}

/// The window closes: a check it waits on carries on without it.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn closing(s: &mut ShellState) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        dispatch(s, WatchEvent::Closing, None);
        s.updater.closing();
    }
}

/// The app is quitting: join a passive install-on-quit and relaunch if armed
/// (upstream `finish_quit`, called from the launch quit path).
pub fn finish_quit() {
    #[cfg(not(target_arch = "wasm32"))]
    stark_updater::finish_quit();
}

/// Restart into the ready update, or open its manual download; a failure says why.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn install(s: &mut ShellState) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if stark_updater::is_suppressed() {
            return;
        }
        stark_updater::install_with(s, |err| {
            INSTALL_RESULT.with(|slot| *slot.borrow_mut() = Some(err));
        });
    }
}

fn percent(fraction: f64) -> String {
    format!("{}", (fraction * 100.0).floor().clamp(0.0, 100.0) as u32)
}

/// `12.4` for 12,400,000 bytes (upstream `megabytes`).
fn megabytes(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_000_000.0)
}

fn busy(s: &ShellState) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use stark_updater::machine::View;
        s.updater.service().is_some_and(|service| {
            let service = service.borrow();
            service.staging_version_now().is_some()
                || service.is_manual_check_active()
                || matches!(service.snapshot().state, View::Checking | View::Starting)
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = s;
        false
    }
}

type ToastEntry = opencode_ui::toast::Entry<crate::canonical_host::StarkToastAction>;

fn update_toast_entry(s: &mut ShellState, id: u64, mut entry: ToastEntry) -> bool {
    use opencode_ui::toast::{Shown, ToastHost};
    entry.id = id;
    for shown in s.toast_mut().stack.entries_mut() {
        if shown.id == id {
            if let Shown::Status(current) = &mut shown.options {
                **current = entry;
                return true;
            }
        }
    }
    false
}

fn show_progress_toast(s: &mut ShellState) -> u64 {
    opencode_ui::toast::show(s, progress_entry(s), None)
}

/// The toast of the check under way, from the service's snapshot.
#[cfg(not(target_arch = "wasm32"))]
fn progress_entry(_s: &ShellState) -> ToastEntry {
    use stark_updater::platform::StageStep;
    let checking = || ToastEntry {
        loading: true,
        ..ToastEntry::new("Checking for updates…", None, true)
    };
    let Some(snapshot) = stark_updater::with_shared_snapshot(|snap| snap.clone()) else {
        return checking();
    };
    let Some(version) = snapshot.staging.clone().filter(|v| !v.is_empty()) else {
        return checking();
    };
    let (title, description, progress) = match snapshot.progress {
        Some(p) if p.step.downloads() => {
            let line = if p.step == (StageStep::Downloading { delta: true }) {
                format!(
                    "{} / {} MB · Delta · {}%",
                    megabytes(p.downloaded),
                    megabytes(p.total),
                    percent(p.fraction().unwrap_or(0.0))
                )
            } else {
                format!(
                    "{} / {} MB · {}%",
                    megabytes(p.downloaded),
                    megabytes(p.total),
                    percent(p.fraction().unwrap_or(0.0))
                )
            };
            (
                format!("Downloading Stark {version}…"),
                Some(line),
                p.fraction().map(|f| f as f32),
            )
        }
        Some(p) if matches!(p.step, StageStep::Patching | StageStep::Unpacking) => {
            let line = match p.fraction() {
                Some(f) => format!("Stark {version} · {}%", percent(f)),
                None => format!("Stark {version}"),
            };
            (
                "Applying update…".to_owned(),
                Some(line),
                p.fraction().map(|f| f as f32),
            )
        }
        Some(p) if p.step == StageStep::Verifying => (
            "Verifying update…".to_owned(),
            Some(format!("Stark {version}")),
            None,
        ),
        _ => (format!("Downloading Stark {version}…"), None, None),
    };
    ToastEntry {
        loading: true,
        progress,
        ..ToastEntry::new(title, description, true)
    }
}

#[cfg(target_arch = "wasm32")]
fn progress_entry(_s: &ShellState) -> ToastEntry {
    ToastEntry {
        loading: true,
        ..ToastEntry::new("Checking for updates…", None, true)
    }
}

fn update_button(
    label: String,
    key: &'static str,
    primary: bool,
    action: crate::canonical_host::StarkToastAction,
) -> opencode_ui::toast::ToastButton<crate::canonical_host::StarkToastAction> {
    use opencode_ui::toast::ToastButton;
    if primary {
        ToastButton::primary(label, action)
    } else {
        ToastButton::secondary(label, action)
    }
    .with_key(key)
}

/// What the check found, in toast `toast` when it still shows, or a new one.
#[cfg(not(target_arch = "wasm32"))]
fn report_result(s: &mut ShellState, toast: Option<u64>, view: Option<StateSnapshot>) {
    use crate::canonical_host::StarkToastAction;
    let Some(view) = view else {
        if let Some(toast) = toast {
            opencode_ui::toast::dismiss_id(s, toast);
        }
        return;
    };
    let version = view.version.clone().unwrap_or_default();
    let later = || {
        update_button(
            "Later".to_owned(),
            "toast-update-later",
            false,
            StarkToastAction::UpdateLater,
        )
    };
    let (entry, secs) = match view.phase {
        "up-to-date" => {
            let description = "You're running the latest version of Stark.".to_string();
            let entry = ToastEntry::new("You're up to date", Some(description), false);
            (entry, Some(opencode_ui::toast::DURATION))
        }
        "ready" => {
            let description = format!("Stark {version} is ready to install");
            let mut entry = ToastEntry::new("Update Ready", Some(description), true);
            entry.buttons = vec![
                update_button(
                    "Restart Now".to_owned(),
                    "toast-update-restart",
                    true,
                    StarkToastAction::UpdateRestart,
                ),
                later(),
            ];
            (entry, None)
        }
        "download-required" => {
            let description = format!("Stark {version} is available to download.");
            let mut entry = ToastEntry::new("Update Available", Some(description), true);
            entry.buttons = vec![
                update_button(
                    "Download Stark".to_owned(),
                    "toast-update-download",
                    true,
                    StarkToastAction::UpdateDownload,
                ),
                later(),
            ];
            (entry, None)
        }
        "installed" => {
            let description = format!(
                "Version {version} is installed. It will run the next time you open Stark."
            );
            (
                ToastEntry::new("Updates", Some(description), false),
                Some(opencode_ui::toast::DURATION),
            )
        }
        "disabled" => {
            let description = if view.error.as_deref() == Some("isolated") {
                "Updates are off in this isolated run (RUNE_DIRS_ROOT)."
            } else {
                "This build is updated outside Stark, for example by your package manager."
            };
            (
                ToastEntry::new("Updates unavailable", Some(description.to_owned()), false),
                Some(opencode_ui::toast::DURATION),
            )
        }
        "error" => {
            let description = view
                .error
                .clone()
                .unwrap_or_else(|| "Update check failed.".to_owned());
            let mut entry = ToastEntry::new("Update Error", Some(description), true);
            entry.buttons = vec![update_button(
                "Retry".to_owned(),
                "toast-update-retry",
                true,
                StarkToastAction::UpdateRetry,
            )];
            (entry, None)
        }
        _ => {
            if let Some(toast) = toast {
                opencode_ui::toast::dismiss_id(s, toast);
            }
            return;
        }
    };
    let shown = toast.is_some_and(|id| update_toast_entry(s, id, entry.clone()));
    if !shown {
        opencode_ui::toast::show(s, entry, secs);
    }
}

/// The pill's words while the check runs on behind it: `Updating 67%`,
/// `Preparing…` or `Checking…` (upstream `pill_label`).
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn pill_label(s: &ShellState) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !matches!(s.update_watch, Watch::Background { .. }) || !busy(s) {
            return None;
        }
        let snapshot = stark_updater::with_shared_snapshot(|snap| snap.clone())?;
        let updating = |fraction: f64| format!("Updating {}%", percent(fraction));
        let label = match (snapshot.staging.as_ref(), snapshot.progress) {
            (Some(_), Some(p)) if p.step.downloads() => updating(p.fraction().unwrap_or(0.0)),
            (Some(_), Some(_)) => "Preparing…".to_owned(),
            (Some(_), None) => updating(0.0),
            (None, _) => "Checking…".to_owned(),
        };
        Some(label)
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

// ---------------------------------------------------------------------------
// App-menu item (upstream `MenuItem` / `run_menu`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
pub enum MenuItem {
    #[default]
    Check,
    Checking,
    Downloading,
    Preparing,
    Restart(String),
    Download(String),
}

fn sanitize_label(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

pub fn menu_item(s: &ShellState) -> MenuItem {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use stark_updater::machine::View;
        let _ = s;
        stark_updater::with_shared_snapshot(|snap| match (&snap.state, snap.progress) {
            (View::Checking, _) => MenuItem::Checking,
            (View::Downloading(_), Some(p)) if !p.step.downloads() => MenuItem::Preparing,
            (View::Downloading(_), _) => MenuItem::Downloading,
            (View::Installing(_), _) => MenuItem::Preparing,
            (View::Ready(v), _) => MenuItem::Restart(v.clone()),
            (View::DownloadRequired(v), _) => MenuItem::Download(v.clone()),
            _ => MenuItem::Check,
        })
        .unwrap_or_default()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = s;
        MenuItem::Check
    }
}

/// The words of the app menu's item; `None` keeps the default (Check for Updates…).
pub fn menu_label(item: &MenuItem) -> Option<String> {
    Some(match item {
        MenuItem::Check => return None,
        MenuItem::Checking => "Checking for Updates…".to_owned(),
        MenuItem::Downloading => "Downloading Update…".to_owned(),
        MenuItem::Preparing => "Preparing Update…".to_owned(),
        MenuItem::Restart(v) => {
            format!("Restart to Update ({})…", sanitize_label(v))
        }
        MenuItem::Download(v) => {
            format!("Download Update ({})…", sanitize_label(v))
        }
    })
}

/// The menu item was chosen: Restart/Download installs, the rest checks.
pub fn run_menu(s: &mut ShellState, tx: &mut rune::Tx) {
    match menu_item(s) {
        MenuItem::Restart(_) | MenuItem::Download(_) => install(s),
        _ => check_with_dialog(s, tx),
    }
}

// ---------------------------------------------------------------------------
// Installed-notice dedupe (upstream `InstalledNoticeState`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InstalledNoticeState {
    #[default]
    None,
    Announced {
        version: String,
    },
}

fn step_installed_notice(state: &mut InstalledNoticeState, view: Option<&StateSnapshot>) -> bool {
    let Some(view) = view else { return false };
    match view.phase {
        "ready" | "download-required" | "installing" => {
            if matches!(state, InstalledNoticeState::Announced { version } if view.version.as_deref() != Some(version.as_str()))
            {
                *state = InstalledNoticeState::None;
            }
            true
        }
        "installed" => {
            let Some(version) = view.version.as_deref().filter(|v| !v.is_empty()) else {
                return false;
            };
            match state {
                InstalledNoticeState::Announced { version: announced } if announced == version => {
                    false
                }
                _ => {
                    *state = InstalledNoticeState::Announced {
                        version: version.to_owned(),
                    };
                    true
                }
            }
        }
        "checking" | "idle" | "error" => false,
        _ => {
            *state = InstalledNoticeState::None;
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Shell poll integration (upstream `UpdaterFeature` schedules)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polled {
    Unchanged,
    Progress,
    Changed,
}

/// One shell tick of updater work: drain Settings' check/install requests,
/// start the service once after the first frame, poll it, advance the
/// progress toast, and mirror the snapshot into Settings. Returns whether the
/// shell must commit.
pub fn poll_shell(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (s, tx);
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut changed = false;

        if std::mem::take(&mut s.settings.update_check_requested) {
            check_with_dialog(s, tx);
        }
        if std::mem::take(&mut s.settings.update_install_requested) {
            install(s);
        }

        if !s.updater_started {
            s.updater_started = true;
            sync_prefs();
            stark_updater::start_if_packaged(s);
            if release_notes_enabled() && needs_whats_new() {
                <ShellState as opencode_kernel::AppFeedback>::toast_succeed(
                    s,
                    format!("Stark {} is ready", build_version()),
                    "You're running the latest version of Stark.".to_owned(),
                );
                mark_seen(build_version());
            }
        }
        stark_updater::poll_owed(s);

        let settled = SETTLED.with(|slot| slot.borrow_mut().take());
        let polled = stark_updater::poll(s, tx);
        let polled = match polled {
            stark_updater::Polled::Unchanged => Polled::Unchanged,
            stark_updater::Polled::Progress => Polled::Progress,
            stark_updater::Polled::Changed => Polled::Changed,
        };
        if polled != Polled::Unchanged {
            changed = true;
        }
        if matches!(s.update_watch, Watch::Showing { .. }) && busy(s) {
            dispatch(s, WatchEvent::Changed, Some(tx));
        }
        if let Some(view) = SETTLED.with(|slot| slot.borrow_mut().take()).or(settled) {
            dispatch(s, WatchEvent::Settled(view), Some(tx));
            changed = true;
        }
        if let Some(err) = INSTALL_RESULT.with(|slot| slot.borrow_mut().take()) {
            if let Some(err) = err {
                <ShellState as opencode_kernel::AppFeedback>::toast_fail(
                    s,
                    "Request failed".to_owned(),
                    err,
                );
            }
            changed = true;
        }

        // Mirror the snapshot into Settings and wake the installed notice.
        let view = stark_updater::state_view(s)
            .as_ref()
            .map(StateSnapshot::from);
        // With no service attached the view is the suppressed placeholder;
        // mirror it only from the initial idle state so a preset snapshot
        // (tests, standalone scenes) is never clobbered.
        let service_attached = s.updater.service().is_some();
        if let Some(view) = &view {
            if service_attached || s.settings.update.phase == "idle" {
                let next = crate::settings::UpdateState::from_view(view);
                if s.settings.update != next {
                    let mut next = next;
                    next.manual = s.settings.update.manual;
                    next.shown_at = Some(crate::clock::now_millis());
                    s.settings.update = next;
                    changed = true;
                }
            }
        }
        let mut notice = s.installed_notice.clone();
        if step_installed_notice(&mut notice, view.as_ref())
            && view.as_ref().is_some_and(|v| v.phase == "installed")
        {
            if let Some(version) = view.as_ref().and_then(|v| v.version.as_deref()) {
                let version = sanitize_label(version);
                <ShellState as opencode_kernel::AppFeedback>::toast_say(
                    s,
                    "Updates".to_owned(),
                    format!(
                        "Version {version} is installed. It will run the next time you open Stark."
                    ),
                );
            }
        }
        if notice != s.installed_notice {
            s.installed_notice = notice;
        }

        if polled == Polled::Progress
            || matches!(
                s.settings.update.phase,
                "checking" | "downloading" | "installing"
            )
        {
            tx.wake_after(std::time::Duration::from_millis(100));
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_shape_matches_supervisor_expectation() {
        let banner = version_banner();
        assert!(banner.starts_with("stark-rune "));
        assert!(banner.contains(&format!(" ({})", build_channel())));
        assert!(banner.contains(build_version()));
    }

    #[test]
    fn watch_check_then_settle_reports() {
        let mut watch = Watch::Idle;
        assert!(matches!(
            step_watch(&mut watch, WatchEvent::Requested),
            WatchEffect::Check
        ));
        let effect = step_watch(
            &mut watch,
            WatchEvent::Started {
                ticket: Some(7),
                toast: 3,
            },
        );
        assert!(matches!(effect, WatchEffect::None));
        assert!(matches!(
            watch,
            Watch::Showing {
                ticket: 7,
                toast: 3
            }
        ));
        let effect = step_watch(&mut watch, WatchEvent::Closed(3));
        assert!(matches!(effect, WatchEffect::None));
        assert!(matches!(watch, Watch::Background { ticket: 7 }));
    }
}
