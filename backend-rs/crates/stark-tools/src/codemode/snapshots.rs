//! Suspended Code Mode run snapshots — a port of upstream
//! `packages/core/src/codemode/snapshot-file.ts` (MIT, OpenCode authors).
//!
//! File layout: magic + version byte + u32-LE header length + header JSON +
//! program state bytes. The header records the run-state format version,
//! run/session ids, and the display state (rows/files) the resumed run
//! restores. A damaged or foreign file reads as missing (and is deleted).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Marks a file as a Code Mode snapshot, so a foreign file is refused
/// before its header is decoded.
pub const MAGIC: &str = "OPENCODE_CODEMODE_SNAPSHOT";
pub const VERSION: u8 = 1;
/// The most a snapshot file may hold, header included.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
/// Upstream `RUN_STATE_FORMAT` in packages/core/src/codemode/tool.ts: saved
/// state is checked against this format, not the OpenCode build version.
pub const RUN_STATE_FORMAT: &str = "run-state/1";

const VERSION_OFFSET: usize = MAGIC.len();
const LENGTH_OFFSET: usize = VERSION_OFFSET + 1;
const HEADER_OFFSET: usize = LENGTH_OFFSET + 4;
const EXTENSION: &str = ".snapshot";

/// What a suspended run saves beside its program (upstream
/// `CodeModeSnapshots.Header`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    /// The run state format (`RUN_STATE_FORMAT`); older builds saved their
    /// OpenCode version here instead.
    pub fingerprint: String,
    #[serde(rename = "runID")]
    pub run_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    /// Opaque run display state: step rows, diff files, call sequence.
    pub state: Value,
    /// Whether `bytes` holds a suspended REPL session snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repl: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Saved {
    pub header: Header,
    pub bytes: Vec<u8>,
}

pub fn snapshot_dir(harness_root: &Path) -> PathBuf {
    harness_root
        .join(".deep_agents")
        .join("codemode")
        .join("snapshots")
}

fn snapshot_file(harness_root: &Path, run_id: &str) -> PathBuf {
    snapshot_dir(harness_root).join(format!("{run_id}{EXTENSION}"))
}

/// A run ID becomes a file name, so it must stay one path segment.
fn safe_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id != "."
        && run_id != ".."
        && !run_id.contains('/')
        && !run_id.contains('\\')
        && !run_id.contains('\0')
}

/// Upstream `CodeModeTool.lost`: a wait whose saved state is gone or cannot
/// be resumed by this build fails with this message.
pub fn lost_text(run_id: &str) -> String {
    format!(
        "Script {run_id} was lost: its saved state is gone or can't be resumed by this OpenCode build."
    )
}

pub fn write(harness_root: &Path, header: &Header, bytes: &[u8]) -> Result<(), String> {
    if !safe_run_id(&header.run_id) {
        return Err(format!(
            "Could not save Code Mode snapshot {:?}",
            header.run_id
        ));
    }
    let json = serde_json::to_string(header).map_err(|error| error.to_string())?;
    let size = HEADER_OFFSET + json.len() + bytes.len();
    if size > MAX_BYTES {
        return Err(format!(
            "Code mode snapshot is {size} bytes, over the {MAX_BYTES} byte limit"
        ));
    }
    let directory = snapshot_dir(harness_root);
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    // Upstream: directory 0o700, temporary file 0o600 (non-Windows).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    let temporary = directory.join(format!("{}.{}.tmp", header.run_id, uuid::Uuid::new_v4()));
    let target = snapshot_file(harness_root, &header.run_id);
    let mut content = Vec::with_capacity(size);
    content.extend_from_slice(MAGIC.as_bytes());
    content.push(VERSION);
    content.extend_from_slice(&(json.len() as u32).to_le_bytes());
    content.extend_from_slice(json.as_bytes());
    content.extend_from_slice(bytes);
    // The temporary file sits beside its destination so the rename replaces
    // it atomically on the same file system.
    let wrote: std::io::Result<()> = {
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .and_then(|mut file| file.write_all(&content).and_then(|()| file.sync_all()))
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&temporary, &content)
        }
    };
    #[cfg(unix)]
    if wrote.is_ok() {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    wrote
        .and_then(|()| std::fs::rename(&temporary, &target))
        .map_err(|_error| {
            let _ = std::fs::remove_file(&temporary);
            // Upstream `WriteError.message`.
            format!("Could not save Code Mode snapshot {:?}", header.run_id)
        })
}

/// A missing or unreadable snapshot is none; a damaged one is deleted
/// before returning none.
pub fn read(harness_root: &Path, run_id: &str) -> Option<Saved> {
    if !safe_run_id(run_id) {
        return None;
    }
    let target = snapshot_file(harness_root, run_id);
    let content = std::fs::read(&target).ok()?;
    let parsed = parse(&content).filter(|saved| saved.header.run_id == run_id);
    match parsed {
        Some(saved) => Some(saved),
        None => {
            let _ = std::fs::remove_file(&target);
            None
        }
    }
}

pub fn remove(harness_root: &Path, run_id: &str) {
    if safe_run_id(run_id) {
        let _ = std::fs::remove_file(snapshot_file(harness_root, run_id));
    }
}

/// Upstream retention (snapshot-file.ts): kept snapshots live 7 days;
/// unkept files (and stale temporaries) are removed after a 1-hour
/// grace so in-progress writes survive. Unknown mtime never deletes.
const RETENTION: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);
const GRACE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub fn sweep(harness_root: &Path, keep: &std::collections::HashSet<String>) {
    let directory = snapshot_dir(harness_root);
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let kept_run = name
            .strip_suffix(EXTENSION)
            .filter(|run_id| keep.contains(*run_id));
        let is_target = name.ends_with(EXTENSION) || name.ends_with(".tmp");
        if !is_target {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = metadata.modified() else {
            continue;
        };
        let age_limit = if kept_run.is_some() { RETENTION } else { GRACE };
        let cutoff = now
            .checked_sub(age_limit)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if mtime < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn parse(content: &[u8]) -> Option<Saved> {
    if content.len() < HEADER_OFFSET || content.len() > MAX_BYTES {
        return None;
    }
    if &content[..MAGIC.len()] != MAGIC.as_bytes() || content[VERSION_OFFSET] != VERSION {
        return None;
    }
    let length = u32::from_le_bytes([
        content[LENGTH_OFFSET],
        content[LENGTH_OFFSET + 1],
        content[LENGTH_OFFSET + 2],
        content[LENGTH_OFFSET + 3],
    ]) as usize;
    let end = HEADER_OFFSET.checked_add(length)?;
    if length == 0 || end > content.len() {
        return None;
    }
    let header: Header = serde_json::from_slice(&content[HEADER_OFFSET..end]).ok()?;
    Some(Saved {
        header,
        bytes: content[end..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn header(run_id: &str) -> Header {
        Header {
            fingerprint: RUN_STATE_FORMAT.to_string(),
            run_id: run_id.to_string(),
            session_id: "chat-1".to_string(),
            state: json!({"toolCalls": []}),
            repl: None,
        }
    }

    #[test]
    fn write_read_round_trip_and_damage_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &header("cm_abc"), b"program-bytes").unwrap();
        let saved = read(dir.path(), "cm_abc").expect("saved");
        assert_eq!(saved.bytes, b"program-bytes");
        assert_eq!(saved.header.session_id, "chat-1");

        // Foreign content is refused and deleted.
        let file = snapshot_file(dir.path(), "cm_bad");
        std::fs::write(&file, b"not a snapshot").unwrap();
        assert!(read(dir.path(), "cm_bad").is_none());
        assert!(!file.exists());

        // A header naming another run is discarded.
        write(dir.path(), &header("cm_other"), b"x").unwrap();
        std::fs::copy(
            snapshot_file(dir.path(), "cm_other"),
            snapshot_file(dir.path(), "cm_mismatch"),
        )
        .unwrap();
        assert!(read(dir.path(), "cm_mismatch").is_none());

        // Oversized writes fail with the upstream-shaped message.
        let error = write(dir.path(), &header("cm_big"), &vec![0u8; MAX_BYTES]).unwrap_err();
        assert!(error.contains("over the"), "{error}");

        assert!(read(dir.path(), "../escape").is_none());
    }

    #[test]
    fn sweep_removes_stale_unkept_and_expired_kept_only() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &header("cm_kept_old"), b"x").unwrap();
        write(dir.path(), &header("cm_kept_fresh"), b"x").unwrap();
        write(dir.path(), &header("cm_orphan_old"), b"x").unwrap();
        write(dir.path(), &header("cm_orphan_fresh"), b"x").unwrap();
        let temporary = snapshot_dir(dir.path()).join("cm_live.1234.tmp");
        std::fs::write(&temporary, b"partial").unwrap();
        let age = |path: &Path, secs: u64| {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
                .unwrap();
        };
        age(&snapshot_file(dir.path(), "cm_kept_old"), 8 * 24 * 60 * 60);
        age(&snapshot_file(dir.path(), "cm_orphan_old"), 2 * 60 * 60);
        let keep: std::collections::HashSet<String> = ["cm_kept_old", "cm_kept_fresh"]
            .into_iter()
            .map(str::to_string)
            .collect();
        sweep(dir.path(), &keep);
        assert!(!snapshot_file(dir.path(), "cm_kept_old").exists());
        assert!(snapshot_file(dir.path(), "cm_kept_fresh").exists());
        assert!(!snapshot_file(dir.path(), "cm_orphan_old").exists());
        assert!(snapshot_file(dir.path(), "cm_orphan_fresh").exists());
        assert!(temporary.exists(), "in-progress temp survives the grace");
    }
}
