//! Durable command admission records.
//!
//! A `command_id` retry must return the original admission even after a
//! restart. Records are therefore written before the `202` is acknowledged:
//!
//! 1. look up `(chat_id, command_id)`;
//! 2. record the receipt atomically;
//! 3. only then let the caller spawn the run.
//!
//! The file is bounded to [`MAX_COMMAND_RECORDS`] so a long-lived harness does
//! not grow without limit. The oldest record is evicted first.

use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

/// How many command ids stay replayable. A retry normally happens within
/// seconds; the bound keeps a long-lived server from growing forever.
pub const MAX_COMMAND_RECORDS: usize = 256;

const LEDGER_VERSION: u32 = 1;

/// The admission response that a retried command must receive unchanged.
///
/// Field names match the `202` body (`RunAccepted` in `stark-protocol`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionReceipt {
    pub chat_id: String,
    pub run_id: String,
    pub after_seq: u64,
    pub route_warning: Option<String>,
    pub agent_hash: String,
    pub agent_changed: bool,
}

/// Result of looking up a command id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandLookup {
    /// This command has not been admitted under this id.
    New,
    /// Same id and payload: return the original admission.
    Replay(AdmissionReceipt),
    /// Same id, different payload.
    Mismatch,
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("command ledger I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("command ledger JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported command ledger version {0}")]
    UnsupportedVersion(u32),
}

/// Port used by admission. Implementations must be safe for concurrent calls.
pub trait CommandLedger: Send + Sync {
    fn lookup(&self, chat_id: &str, command_id: &str, fingerprint: u64) -> CommandLookup;
    fn record(
        &self,
        chat_id: &str,
        command_id: &str,
        fingerprint: u64,
        receipt: &AdmissionReceipt,
    ) -> Result<(), LedgerError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LedgerEntry {
    chat_id: String,
    command_id: String,
    fingerprint: u64,
    receipt: AdmissionReceipt,
}

#[derive(Debug, Serialize, Deserialize)]
struct LedgerFile {
    version: u32,
    entries: Vec<LedgerEntry>,
}

impl LedgerFile {
    fn current(entries: Vec<LedgerEntry>) -> Self {
        Self {
            version: LEDGER_VERSION,
            entries,
        }
    }
}

fn lookup_in(
    entries: &VecDeque<LedgerEntry>,
    chat_id: &str,
    command_id: &str,
    fingerprint: u64,
) -> CommandLookup {
    entries
        .iter()
        .find(|entry| entry.chat_id == chat_id && entry.command_id == command_id)
        .map_or(CommandLookup::New, |entry| {
            if entry.fingerprint == fingerprint {
                CommandLookup::Replay(entry.receipt.clone())
            } else {
                CommandLookup::Mismatch
            }
        })
}

fn record_in(
    entries: &mut VecDeque<LedgerEntry>,
    chat_id: &str,
    command_id: &str,
    fingerprint: u64,
    receipt: &AdmissionReceipt,
) {
    entries.retain(|entry| !(entry.chat_id == chat_id && entry.command_id == command_id));
    entries.push_back(LedgerEntry {
        chat_id: chat_id.to_string(),
        command_id: command_id.to_string(),
        fingerprint,
        receipt: receipt.clone(),
    });
    while entries.len() > MAX_COMMAND_RECORDS {
        entries.pop_front();
    }
}

/// Non-durable ledger used by tests and by callers that deliberately run
/// without a harness root.
#[derive(Debug, Default)]
pub struct MemoryCommandLedger {
    entries: Mutex<VecDeque<LedgerEntry>>,
}

impl MemoryCommandLedger {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<LedgerEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl CommandLedger for MemoryCommandLedger {
    fn lookup(&self, chat_id: &str, command_id: &str, fingerprint: u64) -> CommandLookup {
        lookup_in(&self.lock(), chat_id, command_id, fingerprint)
    }

    fn record(
        &self,
        chat_id: &str,
        command_id: &str,
        fingerprint: u64,
        receipt: &AdmissionReceipt,
    ) -> Result<(), LedgerError> {
        record_in(&mut self.lock(), chat_id, command_id, fingerprint, receipt);
        Ok(())
    }
}

/// File-backed ledger. A record is written to a sibling temp file, flushed,
/// then renamed over the ledger so a crash cannot leave a half-written file.
#[derive(Debug)]
pub struct FileCommandLedger {
    path: PathBuf,
    entries: Mutex<VecDeque<LedgerEntry>>,
}

impl FileCommandLedger {
    /// Open an existing ledger or start a new one when the file is absent.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, LedgerError> {
        let path = path.into();
        let entries = match fs::read(&path) {
            Ok(bytes) => {
                let file: LedgerFile = serde_json::from_slice(&bytes)?;
                if file.version != LEDGER_VERSION {
                    return Err(LedgerError::UnsupportedVersion(file.version));
                }
                file.entries.into_iter().collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => VecDeque::new(),
            Err(error) => return Err(LedgerError::Io(error)),
        };
        Ok(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    /// Open the ledger, but never fail startup because of a corrupt file. The
    /// bad file is kept as `<name>.corrupt` for inspection and the ledger
    /// starts empty.
    pub fn open_or_empty(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match Self::open(&path) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "command ledger unreadable; starting with an empty ledger"
                );
                let corrupt = path.with_file_name(format!(
                    "{}.corrupt",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("command_ledger.json")
                ));
                if let Err(rename_error) = fs::rename(&path, &corrupt) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %rename_error,
                        "could not preserve corrupt command ledger"
                    );
                }
                Self {
                    path,
                    entries: Mutex::new(VecDeque::new()),
                }
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<LedgerEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn persist(&self, entries: &VecDeque<LedgerEntry>) -> Result<(), LedgerError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec(&LedgerFile::current(entries.iter().cloned().collect()))?;
        let tmp = self.path.with_file_name(format!(
            "{}.tmp",
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("command_ledger.json")
        ));
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

impl CommandLedger for FileCommandLedger {
    fn lookup(&self, chat_id: &str, command_id: &str, fingerprint: u64) -> CommandLookup {
        lookup_in(&self.lock(), chat_id, command_id, fingerprint)
    }

    fn record(
        &self,
        chat_id: &str,
        command_id: &str,
        fingerprint: u64,
        receipt: &AdmissionReceipt,
    ) -> Result<(), LedgerError> {
        let mut guard = self.lock();
        let mut next = guard.clone();
        record_in(&mut next, chat_id, command_id, fingerprint, receipt);
        // Persist before mutating the in-memory view: a failed write must not
        // make a command look admitted.
        self.persist(&next)?;
        *guard = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(run_id: &str) -> AdmissionReceipt {
        AdmissionReceipt {
            chat_id: "c1".to_string(),
            run_id: run_id.to_string(),
            after_seq: 7,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        }
    }

    #[test]
    fn file_ledger_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        {
            let ledger = FileCommandLedger::open(&path).unwrap();
            ledger.record("c1", "cmd-1", 11, &receipt("r1")).unwrap();
        }
        let reopened = FileCommandLedger::open(&path).unwrap();
        assert_eq!(
            reopened.lookup("c1", "cmd-1", 11),
            CommandLookup::Replay(receipt("r1"))
        );
        assert_eq!(reopened.lookup("c1", "cmd-1", 12), CommandLookup::Mismatch);
        assert_eq!(reopened.lookup("c1", "cmd-other", 11), CommandLookup::New);
    }

    #[test]
    fn a_failed_record_does_not_mutate_the_in_memory_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("ledger.json");
        let ledger = FileCommandLedger::open(&path).unwrap();
        // Replace the parent directory with a file so persisting fails.
        std::fs::write(dir.path().join("state"), b"not a directory").unwrap();
        assert!(ledger.record("c1", "cmd-1", 11, &receipt("r1")).is_err());
        assert_eq!(ledger.lookup("c1", "cmd-1", 11), CommandLookup::New);
    }

    #[test]
    fn ledger_is_bounded_and_preserves_order() {
        let ledger = MemoryCommandLedger::new();
        for index in 0..MAX_COMMAND_RECORDS + 5 {
            ledger
                .record(
                    "c1",
                    &format!("cmd-{index}"),
                    index as u64,
                    &receipt(&format!("r{index}")),
                )
                .unwrap();
        }
        assert_eq!(ledger.lookup("c1", "cmd-0", 0), CommandLookup::New);
        assert_eq!(ledger.lookup("c1", "cmd-4", 4), CommandLookup::New);
        assert_eq!(
            ledger.lookup(
                "c1",
                &format!("cmd-{}", MAX_COMMAND_RECORDS + 4),
                (MAX_COMMAND_RECORDS + 4) as u64
            ),
            CommandLookup::Replay(receipt(&format!("r{}", MAX_COMMAND_RECORDS + 4)))
        );
    }

    #[test]
    fn a_corrupt_file_is_preserved_and_replaced_with_an_empty_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        std::fs::write(&path, b"{not json").unwrap();
        let ledger = FileCommandLedger::open_or_empty(&path);
        assert_eq!(ledger.lookup("c1", "cmd-1", 11), CommandLookup::New);
        assert!(dir.path().join("command_ledger.json.corrupt").exists());
        ledger.record("c1", "cmd-1", 11, &receipt("r1")).unwrap();
        assert!(path.exists());
    }
}
