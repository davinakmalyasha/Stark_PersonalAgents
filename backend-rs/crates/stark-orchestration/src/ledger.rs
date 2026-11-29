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

const LEDGER_VERSION: u32 = 2;

/// Delivery state for one admitted command.
///
/// A command is written `Pending` before the run is spawned. The server marks
/// it `Admitted` once the run future is live; startup recovery marks a pending
/// command `Abandoned` when no checkpoint proves the run started. Only an
/// admitted receipt is ever replayed as a successful `202`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CommandState {
    #[default]
    Pending,
    Admitted,
    Abandoned,
}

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
    /// Same id and payload, but the run future is not live. The caller may
    /// resume it (for example from the inbox row) instead of replaying it.
    Pending(AdmissionReceipt),
    /// Same id and payload: return the original admission.
    Replay(AdmissionReceipt),
    /// Same id and payload, but the run never started. The caller must not
    /// return a live admission.
    Abandoned(AdmissionReceipt),
    /// Same id, different payload.
    Mismatch,
}

/// A pending command that startup recovery must settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommand {
    pub chat_id: String,
    pub command_id: String,
    pub receipt: AdmissionReceipt,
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
    /// Mark a pending command's run live. Unknown or already-settled commands
    /// are a no-op so a late admission cannot reopen an abandoned receipt.
    fn mark_admitted(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError>;
    /// Mark a pending command abandoned because no run was proven to start.
    fn mark_abandoned(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError>;
    /// Commands still waiting for admission. Used once at startup.
    fn pending(&self) -> Vec<PendingCommand>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LedgerEntry {
    chat_id: String,
    command_id: String,
    fingerprint: u64,
    receipt: AdmissionReceipt,
    #[serde(default)]
    state: CommandState,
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
            if entry.fingerprint != fingerprint {
                return CommandLookup::Mismatch;
            }
            match entry.state {
                CommandState::Abandoned => CommandLookup::Abandoned(entry.receipt.clone()),
                CommandState::Pending => CommandLookup::Pending(entry.receipt.clone()),
                CommandState::Admitted => CommandLookup::Replay(entry.receipt.clone()),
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
        state: CommandState::Pending,
    });
    while entries.len() > MAX_COMMAND_RECORDS {
        entries.pop_front();
    }
}

/// Settle a pending command. Returns whether the in-memory list changed.
fn mark_in(
    entries: &mut VecDeque<LedgerEntry>,
    chat_id: &str,
    command_id: &str,
    state: CommandState,
) -> bool {
    let Some(entry) = entries
        .iter_mut()
        .find(|entry| entry.chat_id == chat_id && entry.command_id == command_id)
    else {
        return false;
    };
    if entry.state != CommandState::Pending {
        return false;
    }
    entry.state = state;
    true
}

fn pending_in(entries: &VecDeque<LedgerEntry>) -> Vec<PendingCommand> {
    entries
        .iter()
        .filter(|entry| entry.state == CommandState::Pending)
        .map(|entry| PendingCommand {
            chat_id: entry.chat_id.clone(),
            command_id: entry.command_id.clone(),
            receipt: entry.receipt.clone(),
        })
        .collect()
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

    fn mark_admitted(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError> {
        mark_in(
            &mut self.lock(),
            chat_id,
            command_id,
            CommandState::Admitted,
        );
        Ok(())
    }

    fn mark_abandoned(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError> {
        mark_in(
            &mut self.lock(),
            chat_id,
            command_id,
            CommandState::Abandoned,
        );
        Ok(())
    }

    fn pending(&self) -> Vec<PendingCommand> {
        pending_in(&self.lock())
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
                match file.version {
                    // v1 had no delivery state and wrote the record before the
                    // run. Treat its entries as admitted so an old successful
                    // retry still replays instead of looking abandoned.
                    1 => file
                        .entries
                        .into_iter()
                        .map(|entry| LedgerEntry {
                            state: CommandState::Admitted,
                            ..entry
                        })
                        .collect(),
                    LEDGER_VERSION => file.entries.into_iter().collect(),
                    version => return Err(LedgerError::UnsupportedVersion(version)),
                }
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

    fn mark_admitted(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError> {
        self.settle(chat_id, command_id, CommandState::Admitted)
    }

    fn mark_abandoned(&self, chat_id: &str, command_id: &str) -> Result<(), LedgerError> {
        self.settle(chat_id, command_id, CommandState::Abandoned)
    }

    fn pending(&self) -> Vec<PendingCommand> {
        pending_in(&self.lock())
    }
}

impl FileCommandLedger {
    fn settle(
        &self,
        chat_id: &str,
        command_id: &str,
        state: CommandState,
    ) -> Result<(), LedgerError> {
        let mut guard = self.lock();
        let mut next = guard.clone();
        if !mark_in(&mut next, chat_id, command_id, state) {
            return Ok(());
        }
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
            CommandLookup::Pending(receipt("r1"))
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
            CommandLookup::Pending(receipt(&format!("r{}", MAX_COMMAND_RECORDS + 4)))
        );
    }

    #[test]
    fn admitted_command_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        {
            let ledger = FileCommandLedger::open(&path).unwrap();
            ledger.record("c1", "cmd-1", 11, &receipt("r1")).unwrap();
            ledger.mark_admitted("c1", "cmd-1").unwrap();
        }
        let reopened = FileCommandLedger::open(&path).unwrap();
        assert_eq!(
            reopened.lookup("c1", "cmd-1", 11),
            CommandLookup::Replay(receipt("r1"))
        );
        assert!(reopened.pending().is_empty());
    }

    #[test]
    fn abandoned_command_is_not_replayed_as_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        {
            let ledger = FileCommandLedger::open(&path).unwrap();
            ledger.record("c1", "cmd-1", 11, &receipt("r1")).unwrap();
            ledger.mark_abandoned("c1", "cmd-1").unwrap();
            ledger.mark_admitted("c1", "cmd-1").unwrap();
        }
        let reopened = FileCommandLedger::open(&path).unwrap();
        assert_eq!(
            reopened.lookup("c1", "cmd-1", 11),
            CommandLookup::Abandoned(receipt("r1"))
        );
    }

    #[test]
    fn a_v1_ledger_loads_its_entries_as_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        let value = serde_json::json!({
            "version": 1,
            "entries": [{
                "chat_id": "c1",
                "command_id": "cmd-1",
                "fingerprint": 11,
                "receipt": {
                    "chat_id": "c1",
                    "run_id": "r1",
                    "after_seq": 7,
                    "route_warning": null,
                    "agent_hash": "hash",
                    "agent_changed": false
                }
            }]
        });
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let ledger = FileCommandLedger::open(&path).unwrap();
        assert_eq!(
            ledger.lookup("c1", "cmd-1", 11),
            CommandLookup::Replay(receipt("r1"))
        );
        assert!(ledger.pending().is_empty());
    }

    #[test]
    fn pending_commands_are_reported_until_settled() {
        let ledger = MemoryCommandLedger::new();
        ledger.record("c1", "cmd-1", 11, &receipt("r1")).unwrap();
        ledger.record("c2", "cmd-2", 12, &receipt("r2")).unwrap();
        ledger.mark_admitted("c1", "cmd-1").unwrap();
        let pending = ledger.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].command_id, "cmd-2");
        ledger.mark_abandoned("c2", "cmd-2").unwrap();
        assert!(ledger.pending().is_empty());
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
