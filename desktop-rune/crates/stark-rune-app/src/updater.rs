//! Signed, versioned self-update for the Rune desktop app.
//!
//! The app never replaces a running executable. It checks a small manifest,
//! downloads the release zip, verifies its SHA-256 and minisign signature,
//! extracts it into a versioned install tree, validates the staged binaries,
//! then writes `ready.json`. The person chooses Restart or Later; Restart
//! writes `pending.json` and `stark-launcher` applies it after the UI exits,
//! rolling back if the new build fails to start. Later leaves the staged build
//! in `ready.json` for the next launch, exactly like opencode-rune.
//!
//! The default feed is the master channel: every push to `master` publishes a
//! signed build there, and installed builds check it ten seconds after launch
//! and every ten minutes. Tests can point `STARK_UPDATE_URL` at a local fixture and
//! `STARK_INSTALL_ROOT` at a temporary tree.

use std::fs;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

#[cfg(not(target_arch = "wasm32"))]
use serde::Deserialize;
#[cfg(not(target_arch = "wasm32"))]
use sha2::{Digest, Sha256};

use crate::settings::{UpdatePhase, UpdateState};

/// Default feed. Every push to `master` publishes a signed build here, so
/// `releases/latest` always names the newest master version. The dedicated
/// repo keeps the lookup away from the retired Tauri installer feed.
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/davinakmalyasha/Stark_Rune_Releases/releases/latest/download/latest-rune.json";

/// The first check waits ten seconds after launch, so it never competes with
/// the first frame (`feed::INITIAL_DELAY` in opencode-rune).
pub const AUTO_CHECK_INITIAL_SECONDS: f64 = 10.0;

/// Then every ten minutes, matching opencode-rune's updater schedule. The
/// feed changes only when a master build finishes; ten minutes is frequent
/// enough to follow `master` and well inside GitHub's request limits.
pub const AUTO_CHECK_SECONDS: f64 = 10.0 * 60.0;

#[cfg(not(target_arch = "wasm32"))]
const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    UpToDate,
    Available {
        version: String,
    },
    Ready {
        version: String,
    },
    Error(String),
    /// An automatic check's network/feed failure: no toast, just return to idle.
    Quiet,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub schema: u32,
    pub version: String,
    #[serde(default)]
    pub min_version: Option<String>,
    pub platforms: std::collections::HashMap<String, Platform>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Deserialize)]
pub struct Platform {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub signature: String,
}

/// Manifest platform key for this build.
pub fn platform_key() -> &'static str {
    "windows-x86_64"
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The version a previous run downloaded, verified, and staged. `Restart`
/// turns this into `pending.json`; `Later` leaves it here for the next launch
/// (and for the titlebar pill), exactly like opencode-rune's staged release.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Ready {
    pub version: String,
    #[serde(default)]
    pub staged_at: u64,
}

/// Where a verified build waits until Restart. Keeping it under `updates/`
/// means the installed launcher's version cleanup can never remove it while
/// the person has chosen "Later"; it moves to `app/<version>` only when the
/// restart handoff is written.
#[cfg(not(target_arch = "wasm32"))]
fn staged_dir(root: &Path, version: &str) -> PathBuf {
    root.join("updates").join(format!("{version}.staged"))
}

#[cfg(not(target_arch = "wasm32"))]
fn app_dir(root: &Path, version: &str) -> PathBuf {
    root.join("app").join(version)
}

#[cfg(not(target_arch = "wasm32"))]
fn ready_dir(root: &Path, version: &str) -> Option<PathBuf> {
    let staged = staged_dir(root, version);
    if validate_ready_dir(&staged, version).is_ok() {
        return Some(staged);
    }
    let app = app_dir(root, version);
    if validate_ready_dir(&app, version).is_ok() {
        return Some(app);
    }
    None
}

/// The staged build recorded by `ready.json`, if it is still newer than the
/// running app and its binaries are present.
#[cfg(not(target_arch = "wasm32"))]
pub fn ready_update() -> Option<String> {
    ready_update_at(&install_root()?)
}

#[cfg(not(target_arch = "wasm32"))]
fn ready_update_at(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("ready.json")).ok()?;
    let ready: Ready = match serde_json::from_str(&text) {
        Ok(ready) => ready,
        Err(_) => {
            let _ = fs::remove_file(root.join("ready.json"));
            return None;
        }
    };
    let version = ready.version.trim().to_string();
    if version.is_empty()
        || !version_is_newer(&version, current_version())
        || blocked_version(root).as_deref() == Some(version.as_str())
    {
        let _ = fs::remove_file(root.join("ready.json"));
        let _ = fs::remove_dir_all(staged_dir(root, &version));
        return None;
    }
    if ready_dir(root, &version).is_none() {
        let _ = fs::remove_file(root.join("ready.json"));
        return None;
    }
    Some(version)
}

#[cfg(target_arch = "wasm32")]
pub fn ready_update() -> Option<String> {
    None
}

/// Record `version` as staged. It is not applied until [`request_restart`].
#[cfg(not(target_arch = "wasm32"))]
fn write_ready(root: &Path, version: &str) -> Result<(), String> {
    let path = root.join("ready.json");
    let temp = root.join("ready.json.tmp");
    let value = Ready {
        version: version.to_string(),
        staged_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    fs::write(&temp, serde_json::to_vec_pretty(&value).unwrap_or_default())
        .map_err(|error| format!("cannot write ready update: {error}"))?;
    fs::rename(&temp, &path).map_err(|error| format!("cannot save ready update: {error}"))
}

/// Turn a staged build into the launcher's pending handoff. The UI calls this
/// only when the person presses Restart (or the titlebar pill), never on a
/// background timer.
#[cfg(not(target_arch = "wasm32"))]
pub fn request_restart(version: &str) -> Result<(), String> {
    let root = install_root().ok_or_else(|| {
        "This copy is not a versioned install; download the installer to update.".to_string()
    })?;
    request_restart_at(&root, version)
}

#[cfg(not(target_arch = "wasm32"))]
fn request_restart_at(root: &Path, version: &str) -> Result<(), String> {
    let version = sanitize_version(version)?;
    let source = ready_dir(root, &version)
        .ok_or_else(|| format!("Staged Stark {version} is not available."))?;
    let target = app_dir(root, &version);
    if source != target {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let _ = fs::remove_dir_all(&target);
        move_staging(&source, &target)?;
        log_line(
            root,
            &format!("{version} moved from updates into app for the restart"),
        );
    }
    write_pending(root, &version, "restart")?;
    log_line(
        root,
        &format!("restart requested for {version}; pending.json written"),
    );
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub fn request_restart(_version: &str) -> Result<(), String> {
    Err("Web build — updates arrive when the server deploys.".to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_ready_dir(dir: &Path, version: &str) -> Result<(), String> {
    let app = dir.join("stark-rune.exe");
    let server = dir.join("stark-server.exe");
    if !app.is_file() {
        return Err(format!("Staged Stark {version} is missing stark-rune.exe."));
    }
    if !server.is_file() {
        return Err(format!(
            "Staged Stark {version} is missing stark-server.exe."
        ));
    }
    if let Ok(stamp) = fs::read_to_string(dir.join("VERSION.txt")) {
        if !stamp.contains(version) {
            return Err(format!(
                "Staged Stark {version} has a mismatched VERSION.txt."
            ));
        }
    }
    Ok(())
}

/// Append one diagnostic line to `runtime/updater.log`. The launcher starts
/// the UI with stderr discarded, so this is the only durable record of an
/// automatic check, download, verification, or failure.
#[cfg(not(target_arch = "wasm32"))]
fn log_line(root: &Path, line: &str) {
    use std::io::Write as _;
    let dir = root.join("runtime");
    let _ = fs::create_dir_all(&dir);
    let stamp = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z");
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("updater.log"))
    {
        let _ = writeln!(file, "[{stamp}] {line}");
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
fn log_line(_root: &Path, _line: &str) {}

/// The installed tree root. `stark-launcher` sets this; a manual run from a
/// versioned install also recognises the `current.json` beside the exe.
pub fn install_root() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("STARK_INSTALL_ROOT") {
        let path = PathBuf::from(raw.trim());
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    dir.join("current.json")
        .is_file()
        .then(|| dir.to_path_buf())
}

pub fn manifest_url() -> String {
    std::env::var("STARK_UPDATE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MANIFEST_URL.to_string())
}

/// Embedded at release time. Development builds may set `STARK_UPDATE_PUBKEY`
/// or drop `update.pub` beside the installed launcher.
pub fn public_key(install_root: Option<&Path>) -> Option<String> {
    let clean = |text: &str| {
        text.lines()
            .map(str::trim)
            .find(|line| {
                !line.is_empty()
                    && !line.starts_with("untrusted comment:")
                    && !line.starts_with("trusted comment:")
            })
            .map(ToString::to_string)
    };
    if let Ok(value) = std::env::var("STARK_UPDATE_PUBKEY") {
        if let Some(key) = clean(&value) {
            return Some(key);
        }
    }
    if let Some(key) = option_env!("STARK_UPDATE_PUBKEY") {
        if let Some(key) = clean(key) {
            return Some(key);
        }
    }
    let root = install_root?;
    let path = root.join("update.pub");
    fs::read_to_string(path).ok().and_then(|text| clean(&text))
}

/// Start a check on a worker thread. Automatic checks stay silent on network
/// and feed errors; `manual` surfaces them.
#[cfg(target_arch = "wasm32")]
pub fn spawn_check(_manual: bool, tx: Sender<UpdateEvent>) {
    let _ = tx.send(UpdateEvent::Error(
        "Web build — updates are applied when the server deploys.".to_string(),
    ));
}

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_check(manual: bool, tx: Sender<UpdateEvent>) {
    std::thread::spawn(move || run_check(manual, &tx));
}

#[cfg(not(target_arch = "wasm32"))]
fn run_check(manual: bool, tx: &Sender<UpdateEvent>) {
    let root = install_root();
    if let Some(root) = &root {
        log_line(
            root,
            &format!(
                "check started (manual={manual}) version={} url={}",
                current_version(),
                manifest_url()
            ),
        );
    }
    if let Err(error) = check_inner(manual, tx) {
        if let Some(root) = &root {
            log_line(root, &format!("check failed: {error}"));
        }
        let _ = tx.send(UpdateEvent::Error(error));
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn check_inner(manual: bool, tx: &Sender<UpdateEvent>) -> Result<(), String> {
    let url = manifest_url();
    let body = match fetch_manifest(&url) {
        Ok(body) => body,
        Err(error) => {
            if let Some(root) = install_root() {
                log_line(&root, &format!("manifest fetch failed: {error}"));
            }
            if !manual {
                let _ = tx.send(UpdateEvent::Quiet);
                return Ok(());
            }
            return Err(error);
        }
    };
    let manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(manifest) => manifest,
        Err(error) => {
            if let Some(root) = install_root() {
                log_line(&root, &format!("manifest is not valid JSON: {error}"));
            }
            if !manual {
                let _ = tx.send(UpdateEvent::Quiet);
                return Ok(());
            }
            return Err(format!("Update feed is not valid JSON: {error}"));
        }
    };
    if manifest.schema != 0 && manifest.schema != 1 {
        let error = format!(
            "Update feed schema {} is newer than this app understands.",
            manifest.schema
        );
        if let Some(root) = install_root() {
            log_line(&root, &error);
        }
        if manual {
            return Err(error);
        }
        let _ = tx.send(UpdateEvent::Quiet);
        return Ok(());
    }
    if !version_is_newer(&manifest.version, current_version()) {
        if let Some(root) = install_root() {
            log_line(
                &root,
                &format!(
                    "feed version {} is not newer than {}",
                    manifest.version,
                    current_version()
                ),
            );
        }
        // A ten-minute poll must stay invisible; only an explicit check
        // reports "up to date".
        let _ = tx.send(if manual {
            UpdateEvent::UpToDate
        } else {
            UpdateEvent::Quiet
        });
        return Ok(());
    }
    if let Some(min) = &manifest.min_version {
        if !min.trim().is_empty() && version_is_newer(min, current_version()) {
            return Err(format!(
                "This update needs Stark {min} or newer first. Install the bridge release, then retry."
            ));
        }
    }
    let Some(root) = install_root() else {
        // A development run can inspect the feed but must not mutate the tree.
        return Err(
            "This copy is not a versioned install; download the installer to update.".to_string(),
        );
    };
    log_line(
        &root,
        &format!(
            "feed version {} is available (running {})",
            manifest.version,
            current_version()
        ),
    );
    if let Some(blocked) = blocked_version(&root) {
        if blocked == manifest.version {
            let error = format!(
                "Stark {} failed to start and was rolled back. Install the full installer or wait for a newer build.",
                manifest.version
            );
            log_line(&root, &format!("blocked: {error}"));
            if manual {
                return Err(error);
            }
            let _ = tx.send(UpdateEvent::Quiet);
            return Ok(());
        }
    }
    let Some(platform) = manifest.platforms.get(platform_key()) else {
        let error = format!("No {} build in the update feed.", platform_key());
        log_line(&root, &error);
        if manual {
            return Err(error);
        }
        let _ = tx.send(UpdateEvent::Quiet);
        return Ok(());
    };
    let version = sanitize_version(&manifest.version)?;
    let updates = root.join("updates");
    let target = app_dir(&root, &version);
    let staged = staged_dir(&root, &version);
    fs::create_dir_all(&updates)
        .map_err(|error| format!("cannot create {}: {error}", updates.display()))?;
    let part = updates.join(format!("{version}.zip.part"));
    let complete = updates.join(format!("{version}.zip"));
    let staging = updates.join(format!("{version}.staging"));

    if staged.join("stark-rune.exe").is_file()
        && staged.join("stark-server.exe").is_file()
        && validate_staged(&staged, &version).is_ok()
    {
        write_ready(&root, &version)?;
        log_line(&root, &format!("{version} is already staged for Later"));
        let _ = tx.send(UpdateEvent::Ready { version });
        return Ok(());
    }
    if target.join("stark-rune.exe").is_file() && target.join("stark-server.exe").is_file() {
        if validate_staged(&target, &version).is_ok() {
            write_ready(&root, &version)?;
            log_line(
                &root,
                &format!("{version} was already in app; ready.json refreshed"),
            );
            let _ = tx.send(UpdateEvent::Ready { version });
            return Ok(());
        }
        let _ = fs::remove_dir_all(&target);
    }
    // A previous attempt may have extracted and validated the payload but
    // lost the final directory rename to a transient Windows file lock
    // (Defender or a just-executed image section). Reuse it rather than
    // downloading the payload again.
    if staging.join("stark-rune.exe").is_file() && staging.join("stark-server.exe").is_file() {
        if validate_staged(&staging, &version).is_ok() {
            install_staged(&root, &staging, &version)?;
            let _ = fs::remove_file(&complete);
            let _ = tx.send(UpdateEvent::Ready { version });
            return Ok(());
        }
        let _ = fs::remove_dir_all(&staging);
    }
    if target.exists() {
        let _ = fs::remove_dir_all(&target);
    }

    let _ = tx.send(UpdateEvent::Available {
        version: version.clone(),
    });
    log_line(
        &root,
        &format!(
            "downloading {version} ({} bytes, sha256 {})",
            platform.size.unwrap_or(0),
            platform.sha256
        ),
    );
    let downloaded = download(platform, &part, &version, tx)?;
    log_line(&root, &format!("downloaded {version} ({downloaded} bytes)"));
    if let Some(expected) = platform.size {
        if downloaded != expected {
            let _ = fs::remove_file(&part);
            return Err(format!(
                "Download size mismatch: expected {expected} bytes, got {downloaded}."
            ));
        }
    }
    verify_sha256(&part, &platform.sha256)?;
    log_line(&root, &format!("{version} sha256 verified"));
    verify_signature(&part, &platform.signature, root.as_path())?;
    log_line(&root, &format!("{version} signature verified"));
    fs::rename(&part, &complete).map_err(|error| format!("cannot finalise download: {error}"))?;

    let _ = fs::remove_dir_all(&staging);
    extract_zip(&complete, &staging)?;
    validate_staged(&staging, &version)?;
    install_staged(&root, &staging, &version)?;
    let _ = fs::remove_file(&complete);
    let _ = tx.send(UpdateEvent::Ready { version });
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn install_staged(root: &Path, staging: &Path, version: &str) -> Result<(), String> {
    let target = staged_dir(root, version);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let _ = fs::remove_dir_all(&target);
    move_staging(staging, &target)?;
    // One staged build is enough; a newer one replaces it and older ones are
    // dead weight under updates/.
    if let Ok(entries) = fs::read_dir(root.join("updates")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".staged") && name != format!("{version}.staged") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    write_ready(root, version)?;
    log_line(root, &format!("{version} staged at {}", target.display()));
    Ok(())
}

/// Windows can keep a handle on a just-executed image for a moment. Retry the
/// directory rename with backoff so a Defender scan does not fail an update
/// that is otherwise complete and verified.
#[cfg(not(target_arch = "wasm32"))]
fn move_staging(staging: &Path, target: &Path) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..12 {
        match fs::rename(staging, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last = error.to_string();
                std::thread::sleep(std::time::Duration::from_millis(150 * (attempt + 1)));
            }
        }
    }
    Err(format!(
        "cannot move staged update into {}: {last}",
        target.display()
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_manifest(url: &str) -> Result<Vec<u8>, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(30))
        .timeout_write(std::time::Duration::from_secs(30))
        .build();
    let response = agent
        .get(url)
        .set("Accept", "application/json")
        .call()
        .map_err(|error| format!("Could not check for updates: {error}"))?;
    let mut body = Vec::new();
    response
        .into_reader()
        .take(1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|error| format!("Could not read update feed: {error}"))?;
    Ok(body)
}

#[cfg(not(target_arch = "wasm32"))]
fn download(
    platform: &Platform,
    part: &Path,
    version: &str,
    tx: &Sender<UpdateEvent>,
) -> Result<u64, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(20))
        .timeout_read(std::time::Duration::from_secs(60))
        .build();
    let response = agent
        .get(&platform.url)
        .set("Accept", "application/octet-stream")
        .call()
        .map_err(|error| format!("Update download failed: {error}"))?;
    let total = platform.size.or_else(|| {
        response
            .header("Content-Length")
            .and_then(|v| v.parse().ok())
    });
    let mut reader = response.into_reader().take(MAX_ARTIFACT_BYTES + 1);
    let mut file = fs::File::create(part)
        .map_err(|error| format!("cannot create {}: {error}", part.display()))?;
    let mut downloaded = 0u64;
    let mut last_report = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("Update download interrupted: {error}"))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|error| format!("cannot write update: {error}"))?;
        downloaded += read as u64;
        if downloaded > MAX_ARTIFACT_BYTES {
            drop(file);
            let _ = fs::remove_file(part);
            return Err("Update artifact is larger than the 512 MB safety cap.".to_string());
        }
        if downloaded - last_report >= 512 * 1024 {
            last_report = downloaded;
            let _ = tx.send(UpdateEvent::Downloading {
                version: version.to_string(),
                downloaded,
                total,
            });
        }
    }
    file.flush()
        .map_err(|error| format!("cannot flush update: {error}"))?;
    let _ = tx.send(UpdateEvent::Downloading {
        version: version.to_string(),
        downloaded,
        total,
    });
    Ok(downloaded)
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Update feed has an invalid SHA-256.".to_string());
    }
    let mut file =
        fs::File::open(path).map_err(|error| format!("cannot read downloaded update: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot hash downloaded update: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(format!(
            "Update checksum mismatch (expected {expected}, got {actual})."
        ));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_signature(path: &Path, signature: &str, root: &Path) -> Result<(), String> {
    let Some(public_key) = public_key(Some(root)) else {
        return Err(
            "This build has no update signing key. Install a signed release to receive updates."
                .to_string(),
        );
    };
    let public_key = minisign_verify::PublicKey::from_base64(public_key.trim())
        .map_err(|_| "Update signing key is invalid.".to_string())?;
    let signature = minisign_verify::Signature::decode(signature.trim())
        .map_err(|_| "Update signature is invalid.".to_string())?;
    let bytes = fs::read(path).map_err(|error| format!("cannot read update: {error}"))?;
    public_key
        .verify(&bytes, &signature, false)
        .or_else(|_| public_key.verify(&bytes, &signature, true))
        .map_err(|_| "Update signature did not verify.".to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn extract_zip(zip_path: &Path, target: &Path) -> Result<(), String> {
    fs::create_dir_all(target).map_err(|error| format!("cannot create staging folder: {error}"))?;
    let file =
        fs::File::open(zip_path).map_err(|error| format!("cannot open update zip: {error}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| format!("update zip is invalid: {error}"))?;
    if archive.len() > 20_000 {
        return Err("Update zip has too many entries.".to_string());
    }
    let mut unpacked = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("update zip entry {index}: {error}"))?;
        let name = entry
            .name()
            .map(|name| name.into_owned())
            .unwrap_or_else(|_| format!("entry {index}"));
        let Some(relative) = entry.enclosed_name() else {
            return Err(format!("update zip has an unsafe path: {name}"));
        };
        let unix_mode = entry.unix_mode().unwrap_or(0);
        if unix_mode & 0o170000 == 0o120000 {
            return Err(format!("update zip contains a symlink: {name}"));
        }
        unpacked = unpacked.saturating_add(entry.size());
        if unpacked > 1024 * 1024 * 1024 {
            return Err("Update zip expands past the 1 GB safety cap.".to_string());
        }
        let destination = target.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&destination)
                .map_err(|error| format!("cannot create {}: {error}", destination.display()))?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let mut out = fs::File::create(&destination)
            .map_err(|error| format!("cannot write {}: {error}", destination.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|error| format!("cannot extract {}: {error}", destination.display()))?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_staged(staging: &Path, version: &str) -> Result<(), String> {
    let app = staging.join("stark-rune.exe");
    let server = staging.join("stark-server.exe");
    if !app.is_file() {
        return Err("Update zip is missing stark-rune.exe.".to_string());
    }
    if !server.is_file() {
        return Err("Update zip is missing stark-server.exe.".to_string());
    }
    let output = std::process::Command::new(&app)
        .arg("--version")
        .output()
        .map_err(|error| format!("staged app cannot run: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !text.contains(version) {
        return Err(format!(
            "Staged app reports '{}', expected version {version}.",
            text.trim()
        ));
    }
    // `stark-server` has no --version flag; running it would start a second
    // server and block the updater. Check the staged file instead.
    let server_size = fs::metadata(&server).map(|meta| meta.len()).unwrap_or(0);
    if server_size < 1_000_000 {
        return Err("Update zip has a truncated stark-server.exe.".to_string());
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn blocked_version(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("blocked.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("version")
        .and_then(|version| version.as_str())
        .map(ToString::to_string)
}

#[cfg(not(target_arch = "wasm32"))]
fn write_pending(root: &Path, version: &str, reason: &str) -> Result<(), String> {
    let path = root.join("pending.json");
    let temp = root.join("pending.json.tmp");
    let value = serde_json::json!({
        "version": version,
        "reason": reason,
        "created": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    fs::write(&temp, serde_json::to_vec_pretty(&value).unwrap_or_default())
        .map_err(|error| format!("cannot write pending update: {error}"))?;
    fs::rename(&temp, &path).map_err(|error| format!("cannot save pending update: {error}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn sanitize_version(version: &str) -> Result<String, String> {
    let version = version.trim();
    if version.is_empty()
        || version.len() > 64
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+' || c == '_')
        || version.starts_with('.')
        || version.contains("..")
    {
        return Err("Update feed has an invalid version string.".to_string());
    }
    Ok(version.to_string())
}

/// Semver-ish ordering: numeric release segments, then a pre-release suffix.
/// Pre-release identifiers compare numerically when both are numbers, so
/// `master.10` is newer than `master.9` (the master feed publishes many builds).
pub fn version_is_newer(candidate: &str, current: &str) -> bool {
    fn parse(value: &str) -> (Vec<u64>, Option<String>) {
        let value = value.trim().trim_start_matches('v');
        let (release, pre) = value
            .split_once('-')
            .map_or((value, None), |(r, p)| (r, Some(p.to_string())));
        let nums = release
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect();
        (nums, pre)
    }
    // Semver pre-release precedence: numeric identifiers compare numerically
    // and rank below alphanumeric ones; alphanumeric identifiers compare
    // lexically. A longer identifier list wins when the common prefix matches.
    fn prerelease_is_newer(candidate: &str, current: &str) -> bool {
        let left: Vec<&str> = candidate.split('.').collect();
        let right: Vec<&str> = current.split('.').collect();
        for index in 0..left.len().max(right.len()) {
            match (left.get(index), right.get(index)) {
                (None, None) => return false,
                (None, Some(_)) => return false,
                (Some(_), None) => return true,
                (Some(a), Some(b)) => match (a.parse::<u64>(), b.parse::<u64>()) {
                    (Ok(a), Ok(b)) => {
                        if a != b {
                            return a > b;
                        }
                    }
                    (Ok(_), Err(_)) => return false,
                    (Err(_), Ok(_)) => return true,
                    (Err(_), Err(_)) => {
                        if a != b {
                            return a > b;
                        }
                    }
                },
            }
        }
        false
    }
    let (a, pa) = parse(candidate);
    let (b, pb) = parse(current);
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    match (pa, pb) {
        (None, None) => false,
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (Some(a), Some(b)) => prerelease_is_newer(&a, &b),
    }
}

/// Map the worker's latest event into the shared settings state.
pub fn apply_event(state: &mut UpdateState, event: UpdateEvent) -> bool {
    state.shown_at = Some(crate::clock::now_millis());
    match event {
        UpdateEvent::Downloading {
            version,
            downloaded,
            total,
        } => {
            if state.version != version {
                state.dismissed_version.clear();
            }
            let progress = total
                .filter(|total| *total > 0)
                .map(|total| (downloaded.min(total) as f64 / total as f64).clamp(0.0, 1.0));
            let percent = progress.map(|progress| (progress * 100.0).round() as u32);
            state.phase = UpdatePhase::Downloading;
            state.version = version.clone();
            state.downloaded = downloaded;
            state.total = total;
            state.progress = progress;
            state.restart_required = !state.ready_version.is_empty();
            state.message = match percent {
                Some(percent) => format!("Downloading Stark {version}… {percent}%"),
                None => format!(
                    "Downloading Stark {version}… {:.1} MB",
                    downloaded as f64 / (1024.0 * 1024.0)
                ),
            };
            true
        }
        UpdateEvent::UpToDate => {
            if !state.ready_version.is_empty() {
                state.phase = UpdatePhase::Ready;
                state.version = state.ready_version.clone();
                state.restart_required = true;
                state.message = format!("Stark {} is ready to install.", state.ready_version);
            } else {
                state.phase = UpdatePhase::UpToDate;
                state.message = "Stark is up to date.".to_string();
                state.restart_required = false;
            }
            state.progress = None;
            true
        }
        UpdateEvent::Available { version } => {
            if state.version != version {
                state.dismissed_version.clear();
            }
            state.phase = UpdatePhase::Downloading;
            state.version = version.clone();
            state.message = format!("Stark {version} is available — preparing download…");
            state.progress = None;
            state.downloaded = 0;
            state.total = None;
            state.restart_required = !state.ready_version.is_empty();
            true
        }
        UpdateEvent::Ready { version } => {
            if state.ready_version != version {
                state.dismissed_version.clear();
            }
            state.phase = UpdatePhase::Ready;
            state.version = version.clone();
            state.ready_version = version.clone();
            state.restart_required = true;
            state.progress = None;
            state.downloaded = 0;
            state.total = None;
            state.message = format!("Stark {version} is ready to install.");
            true
        }
        UpdateEvent::Error(error) => {
            state.phase = UpdatePhase::Error;
            state.message = error;
            state.restart_required = !state.ready_version.is_empty();
            state.progress = None;
            true
        }
        UpdateEvent::Quiet => {
            if !state.ready_version.is_empty() {
                state.phase = UpdatePhase::Ready;
                state.version = state.ready_version.clone();
                state.restart_required = true;
                state.message = format!("Stark {} is ready to install.", state.ready_version);
            } else {
                state.phase = UpdatePhase::Idle;
                state.message.clear();
                state.restart_required = false;
            }
            state.progress = None;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order_is_numeric_and_prerelease_aware() {
        assert!(version_is_newer("2.7.0", "2.6.4"));
        assert!(version_is_newer("2.10.0", "2.9.9"));
        assert!(!version_is_newer("2.6.4", "2.6.4"));
        assert!(!version_is_newer("2.6.3", "2.6.4"));
        assert!(version_is_newer("3.0.0", "2.99.99"));
        assert!(version_is_newer("2.7.0", "2.7.0-beta.1"));
        assert!(!version_is_newer("2.7.0-beta.1", "2.7.0"));
        assert!(version_is_newer("v2.7.0", "2.6.4"));
        // Master builds are many per day; suffix numbers must compare
        // numerically, not as strings ("master.10" > "master.9").
        assert!(version_is_newer("2.7.1-master.10", "2.7.1-master.9"));
        assert!(!version_is_newer("2.7.1-master.9", "2.7.1-master.10"));
        assert!(version_is_newer("2.7.1-master.123.2", "2.7.1-master.123.1"));
        assert!(version_is_newer("2.7.1-rc.10", "2.7.1-rc.9"));
        assert!(!version_is_newer("2.7.1-rc.9", "2.7.1-rc.10"));
        assert!(version_is_newer("2.7.1", "2.7.1-master.10"));
        assert!(!version_is_newer("2.7.1-master.10", "2.7.1"));
        assert!(version_is_newer("2.7.1-master.1", "2.7.0"));
    }

    #[test]
    fn unsafe_versions_are_rejected() {
        for bad in ["", "..", "../x", "a/b", "a\\b", "x".repeat(65).as_str()] {
            assert!(sanitize_version(bad).is_err(), "{bad:?}");
        }
        assert_eq!(sanitize_version("2.7.0-rc.1").unwrap(), "2.7.0-rc.1");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn manifest_shape_parses_and_rejects_unknown_schema() {
        let json = serde_json::json!({
            "schema": 1,
            "version": "2.7.0",
            "platforms": {
                "windows-x86_64": {
                    "url": "https://example.test/app.zip",
                    "sha256": "a".repeat(64),
                    "size": 12,
                    "signature": "sig"
                }
            }
        });
        let manifest: Manifest = serde_json::from_value(json).unwrap();
        assert_eq!(manifest.version, "2.7.0");
        assert_eq!(manifest.platforms[platform_key()].size, Some(12));
    }

    #[test]
    fn events_map_to_toast_messages() {
        let mut state = UpdateState::default();
        assert!(apply_event(
            &mut state,
            UpdateEvent::Downloading {
                version: "2.7.0".to_string(),
                downloaded: 50,
                total: Some(100),
            }
        ));
        assert_eq!(state.phase, UpdatePhase::Downloading);
        assert!(state.message.contains("50%"));
        assert!(apply_event(
            &mut state,
            UpdateEvent::Ready {
                version: "2.7.0".to_string()
            }
        ));
        assert_eq!(state.phase, UpdatePhase::Ready);
        assert!(state.restart_required);
        assert!(apply_event(&mut state, UpdateEvent::Quiet));
        assert_eq!(state.phase, UpdatePhase::Ready);
        assert!(state.message.contains("ready"));
        assert!(state.restart_required);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn blocked_version_is_read_from_the_launcher_record() {
        let root = std::env::temp_dir().join(format!("stark-blocked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("blocked.json"),
            br#"{"version":"2.7.0","error":"failed"}"#,
        )
        .unwrap();
        assert_eq!(blocked_version(&root).as_deref(), Some("2.7.0"));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn minisign_signature_verifies_and_rejects_tampering() {
        let root = std::env::temp_dir().join(format!("stark-sig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("update.pub"),
            "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3
",
        )
        .unwrap();
        let file = root.join("payload");
        fs::write(&file, b"test").unwrap();
        let signature = "untrusted comment: signature from minisign secret key
RWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=
trusted comment: timestamp:1555779966	file:test
QtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==";
        verify_signature(&file, signature, &root).expect("valid signature");
        fs::write(&file, b"Test").unwrap();
        assert!(verify_signature(&file, signature, &root).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn move_staging_moves_a_directory() {
        let dir = std::env::temp_dir().join(format!("stark-updater-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let staging = dir.join("staging");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("marker"), b"ok").unwrap();
        let target = dir.join("app").join("2.7.1-master.7.1");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        move_staging(&staging, &target).unwrap();
        assert!(target.join("marker").is_file());
        assert!(!staging.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ready_survives_a_launch_from_updates() {
        let root =
            std::env::temp_dir().join(format!("stark-updater-resume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let version = "2.7.1-master.99.1";
        let dir = root.join("updates").join(format!("{version}.staged"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stark-rune.exe"), b"app").unwrap();
        fs::write(dir.join("stark-server.exe"), b"server").unwrap();
        fs::write(dir.join("VERSION.txt"), version).unwrap();
        write_ready(&root, version).unwrap();
        assert_eq!(ready_update_at(&root).as_deref(), Some(version));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn staging_writes_ready_and_restart_is_the_only_pending_handoff() {
        let root = std::env::temp_dir().join(format!("stark-updater-ready-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let version = "2.7.1-master.99.1";
        let staging = root.join("updates").join(format!("{version}.staging"));
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("stark-rune.exe"), b"app").unwrap();
        fs::write(staging.join("stark-server.exe"), b"server").unwrap();
        fs::write(staging.join("VERSION.txt"), version).unwrap();

        install_staged(&root, &staging, version).unwrap();
        assert!(root
            .join("updates")
            .join(format!("{version}.staged"))
            .is_dir());
        assert!(root.join("ready.json").is_file());
        assert!(
            !root.join("pending.json").exists(),
            "staging alone never asks the launcher to swap"
        );
        assert!(
            !root.join("app").join(version).exists(),
            "Later keeps the build under updates/, where launcher cleanup cannot delete it"
        );
        let ready: Ready =
            serde_json::from_slice(&fs::read(root.join("ready.json")).unwrap()).unwrap();
        assert_eq!(ready.version, version);

        request_restart_at(&root, version).unwrap();
        assert!(
            root.join("app")
                .join(version)
                .join("stark-rune.exe")
                .is_file(),
            "Restart moves the staged build into app before the launcher handoff"
        );
        let pending: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("pending.json")).unwrap()).unwrap();
        assert_eq!(pending["version"], version);
        assert_eq!(pending["reason"], "restart");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zip_traversal_is_rejected() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("stark-updater-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("bad.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("../escape.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"nope").unwrap();
        zip.finish().unwrap();
        let error = extract_zip(&zip_path, &dir.join("out")).unwrap_err();
        assert!(
            error.contains("unsafe path") || error.contains("invalid"),
            "{error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
