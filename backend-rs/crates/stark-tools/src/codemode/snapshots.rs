//! Suspended Code Mode run snapshots — a port of upstream
//! `packages/core/src/codemode/snapshot-file.ts` (MIT, OpenCode authors).
//!
//! File layout: magic + version byte + u32-LE header length + header JSON +
//! program state bytes. The header records the worker build fingerprint,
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

const VERSION_OFFSET: usize = MAGIC.len();
const LENGTH_OFFSET: usize = VERSION_OFFSET + 1;
const HEADER_OFFSET: usize = LENGTH_OFFSET + 4;
const EXTENSION: &str = ".snapshot";

/// What a suspended run saves beside its program (upstream
/// `CodeModeSnapshots.Header`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub fingerprint: String,
    #[serde(rename = "runID")]
    pub run_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    /// Opaque run display state: step rows, diff files, call sequence.
    pub state: Value,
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

/// Upstream `CodeModeTool.lost`: a wait whose saved state is gone or from
/// another build fails with this message.
pub fn lost_text(run_id: &str) -> String {
    format!(
        "Script {run_id} was lost: its saved state is gone or from another OpenCode build."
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
    std::fs::write(&temporary, &content)
        .and_then(|()| std::fs::rename(&temporary, &target))
        .map_err(|_error| {
            let _ = std::fs::remove_file(&temporary);
            // Upstream `WriteError.message`.
            format!(
                "Could not save Code Mode snapshot {:?}",
                header.run_id
            )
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
            fingerprint: "fp".to_string(),
            run_id: run_id.to_string(),
            session_id: "chat-1".to_string(),
            state: json!({"toolCalls": []}),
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
}
