//! Run admission and the live-run registry.
//!
//! Transport calls [`RunManager::claim`] before spawning a run. Admission
//! enforces one live run per chat, the machine-wide cap, shutdown state and the
//! durable command ledger. It also registers the live event receiver *before*
//! the caller can return `202`, so early deltas are buffered rather than lost.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use dashmap::DashMap;
use serde_json::{Value, json};
use stark_protocol::{AppState, RunInput, ServerEvent};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::ledger::{AdmissionReceipt, CommandLedger, CommandLookup, MemoryCommandLedger};

/// Default process-wide admission cap. `STARK_MAX_CONCURRENT_RUNS=0` means no
/// cap; any positive value is the maximum number of live runs.
pub const DEFAULT_MAX_RUNS: usize = 10;
pub const MAX_RUNS_ENV: &str = "STARK_MAX_CONCURRENT_RUNS";

/// One cached `AppState` JSON per finished chat. 128 entries cover a long
/// session without growing for the life of the server.
const MAX_CACHED_STATES: usize = 128;

pub(crate) struct RunHandle {
    run_id: String,
    cancel: CancellationToken,
    tx: broadcast::Sender<ServerEvent>,
    steering: Arc<Mutex<VecDeque<RunInput>>>,
    follow_up: Arc<Mutex<VecDeque<RunInput>>>,
    started_at: String,
    workspace_path: String,
    /// Latest live `AppState` produced by the run. Unlike `last_state`, this is
    /// available while the run is still active, so reconnecting clients can
    /// recover the current UI state instead of waiting for the next state event.
    latest: Arc<Mutex<Option<AppState>>>,
    /// Receiver registered at admission, before the `202` is returned. Events
    /// emitted between claim and the first `/events` connection stay buffered
    /// here instead of being dropped for lack of subscribers.
    initial: Mutex<Option<broadcast::Receiver<ServerEvent>>>,
}

pub struct RunAttachment {
    pub run_id: String,
    pub receiver: broadcast::Receiver<ServerEvent>,
}

/// Idempotency record for one client command.
pub struct CommandClaim {
    pub id: String,
    pub fingerprint: u64,
    pub receipt: AdmissionReceipt,
}

pub struct RunClaim {
    pub run_id: String,
    pub latest: Arc<Mutex<Option<AppState>>>,
    pub cancel: CancellationToken,
    pub tx: broadcast::Sender<ServerEvent>,
    pub steering: Arc<Mutex<VecDeque<RunInput>>>,
    pub follow_up: Arc<Mutex<VecDeque<RunInput>>>,
    pub workspace_path: String,
    /// Present when the client supplied a stable `command_id`.
    pub command: Option<CommandClaim>,
}

/// Why `RunManager::claim` refused. `AlreadyRunning` is per chat; `Limit` is
/// the machine-wide cap; `Replay` is a successful idempotent retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimError {
    AlreadyRunning,
    Limit {
        max: usize,
    },
    ShuttingDown,
    Replay(Box<AdmissionReceipt>),
    CommandMismatch,
    /// The command was recorded, but no run ever started. Replaying it would
    /// point the client at a run that does not exist.
    CommandAbandoned(Box<AdmissionReceipt>),
    Ledger(String),
}

impl ClaimError {
    pub fn message(self) -> String {
        match self {
            Self::AlreadyRunning => "This chat already has a running agent.".to_string(),
            Self::Limit { max } => format!(
                "Server run limit reached ({max} concurrent runs, {MAX_RUNS_ENV}). Wait for a run to finish and retry."
            ),
            Self::ShuttingDown => "The server is shutting down.".to_string(),
            Self::Replay(receipt) => {
                format!("Command already admitted as run {}.", receipt.run_id)
            }
            Self::CommandMismatch => {
                "This command_id was already used with a different payload.".to_string()
            }
            Self::CommandAbandoned(_) => {
                "This command was accepted but its run never started. Send the message again with a new command_id.".to_string()
            }
            Self::Ledger(message) => {
                format!("The admission ledger is unavailable: {message}")
            }
        }
    }
}

pub struct RunManager {
    runs: DashMap<String, RunHandle>,
    last_state: DashMap<String, Value>,
    /// FIFO insertion order for `last_state` eviction. DashMap has no
    /// ordering, so the oldest chat is dropped once the cap is reached.
    state_order: Mutex<VecDeque<String>>,
    /// Process-wide admission cap. 0 disables the cap.
    max_runs: usize,
    /// Serializes the length check and insertion so two chats cannot both
    /// take the last slot.
    admission: Mutex<()>,
    /// Set before the first cancellation during shutdown. Every claim path
    /// checks it so a delayed follow-up retry cannot start new work while the
    /// store is being closed.
    shutting_down: AtomicBool,
    ledger: Arc<dyn CommandLedger>,
    /// Process-wide event tap feeding the global `/api/event` stream
    /// (upstream EventFeed bus): every run's broadcast is relayed
    /// here at claim time.
    global_tx: broadcast::Sender<ServerEvent>,
}

impl Default for RunManager {
    fn default() -> Self {
        Self::with_limit(DEFAULT_MAX_RUNS, Arc::new(MemoryCommandLedger::new()))
    }
}

impl RunManager {
    pub fn with_limit(max_runs: usize, ledger: Arc<dyn CommandLedger>) -> Self {
        let (global_tx, _) = broadcast::channel(4096);
        Self {
            runs: DashMap::new(),
            last_state: DashMap::new(),
            state_order: Mutex::new(VecDeque::new()),
            max_runs,
            admission: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            ledger,
            global_tx,
        }
    }

    pub fn from_env(ledger: Arc<dyn CommandLedger>) -> Self {
        Self::with_limit(
            parse_max_runs(std::env::var(MAX_RUNS_ENV).ok().as_deref()),
            ledger,
        )
    }

    pub fn limit(&self) -> usize {
        self.max_runs
    }

    pub fn claim(&self, chat_id: &str, claim: RunClaim) -> Result<(), ClaimError> {
        let RunClaim {
            run_id,
            latest,
            cancel,
            tx,
            steering,
            follow_up,
            workspace_path,
            command,
        } = claim;
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(ClaimError::ShuttingDown);
        }
        if let Some(command) = &command {
            match self
                .ledger
                .lookup(chat_id, &command.id, command.fingerprint)
            {
                CommandLookup::Replay(receipt) => {
                    return Err(ClaimError::Replay(Box::new(receipt)));
                }
                // Pending with a live run means a concurrent duplicate; the
                // original admission is still the answer. Pending with no live
                // run is a crashed admission that the inbox row can resume.
                CommandLookup::Pending(receipt) => {
                    if self.runs.contains_key(chat_id) {
                        return Err(ClaimError::Replay(Box::new(receipt)));
                    }
                }
                CommandLookup::Abandoned(receipt) => {
                    return Err(ClaimError::CommandAbandoned(Box::new(receipt)));
                }
                CommandLookup::Mismatch => return Err(ClaimError::CommandMismatch),
                CommandLookup::New => {}
            }
        }
        if self.runs.contains_key(chat_id) {
            return Err(ClaimError::AlreadyRunning);
        }
        if self.max_runs > 0 && self.runs.len() >= self.max_runs {
            return Err(ClaimError::Limit { max: self.max_runs });
        }
        // Durability before acknowledgement: a command that cannot be
        // recorded must not be admitted.
        if let Some(command) = &command {
            self.ledger
                .record(chat_id, &command.id, command.fingerprint, &command.receipt)
                .map_err(|error| ClaimError::Ledger(error.to_string()))?;
        }
        // Register the live receiver before the run can emit. The client has
        // not opened `/events` yet; without this subscriber, every delta
        // produced between admission and connection is dropped.
        let initial = tx.subscribe();
        self.runs.insert(
            chat_id.to_string(),
            RunHandle {
                run_id,
                cancel,
                tx,
                steering,
                follow_up,
                started_at: Utc::now().to_rfc3339(),
                workspace_path,
                latest,
                initial: Mutex::new(Some(initial)),
            },
        );
        // Relay this run's broadcast into the global tap. A fresh
        // subscription (not `initial`, which the first SSE attach
        // consumes) so the relay lives for the whole run; it ends
        // when the run's senders drop at finish.
        let mut relay_rx = self.runs.get(chat_id).map(|h| h.tx.subscribe());
        if let Some(mut relay_rx) = relay_rx.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let global_tx = self.global_tx.clone();
            handle.spawn(async move {
                loop {
                    match relay_rx.recv().await {
                        Ok(event) => {
                            let _ = global_tx.send(event);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
        Ok(())
    }

    /// Early idempotency check before routing/audit work. `None` means this
    /// command is new; `Some(Ok)` is the original admission; `Some(Err)` is a
    /// reused id with a changed payload.
    pub fn replay_command(
        &self,
        chat_id: &str,
        command_id: &str,
        fingerprint: u64,
    ) -> Option<Result<AdmissionReceipt, ClaimError>> {
        match self.ledger.lookup(chat_id, command_id, fingerprint) {
            CommandLookup::New => None,
            CommandLookup::Pending(receipt) => {
                self.runs.contains_key(chat_id).then_some(Ok(receipt))
            }
            CommandLookup::Replay(receipt) => Some(Ok(receipt)),
            CommandLookup::Abandoned(receipt) => {
                Some(Err(ClaimError::CommandAbandoned(Box::new(receipt))))
            }
            CommandLookup::Mismatch => Some(Err(ClaimError::CommandMismatch)),
        }
    }

    /// The run future is live; a retry may now replay this receipt.
    pub fn admit_command(&self, chat_id: &str, command_id: &str) -> Result<(), ClaimError> {
        self.ledger
            .mark_admitted(chat_id, command_id)
            .map_err(|error| ClaimError::Ledger(error.to_string()))
    }

    /// No run started. A retry must not receive a live admission.
    pub fn abandon_command(&self, chat_id: &str, command_id: &str) -> Result<(), ClaimError> {
        self.ledger
            .mark_abandoned(chat_id, command_id)
            .map_err(|error| ClaimError::Ledger(error.to_string()))
    }

    /// Commands recorded before a restart. The caller checks whether the run
    /// actually started, then calls `admit_command` or `abandon_command`.
    pub fn pending_commands(&self) -> Vec<crate::ledger::PendingCommand> {
        self.ledger.pending()
    }

    pub fn finish(&self, chat_id: &str, state: Option<AppState>) {
        self.runs.remove(chat_id);
        if let Some(state) = state
            && let Ok(value) = serde_json::to_value(&state)
        {
            self.last_state.insert(chat_id.to_string(), value);
            if let Ok(mut order) = self.state_order.lock() {
                order.retain(|id| id != chat_id);
                order.push_back(chat_id.to_string());
                while order.len() > MAX_CACHED_STATES {
                    if let Some(oldest) = order.pop_front() {
                        self.last_state.remove(&oldest);
                    }
                }
            }
        }
    }

    pub fn forget(&self, chat_id: &str) {
        self.last_state.remove(chat_id);
        if let Ok(mut order) = self.state_order.lock() {
            order.retain(|id| id != chat_id);
        }
    }

    pub fn is_running(&self, chat_id: &str) -> bool {
        self.runs.contains_key(chat_id)
    }

    pub fn running_count(&self) -> usize {
        self.runs.len()
    }

    pub fn list_active(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .runs
            .iter()
            .map(|entry| {
                json!({
                    "running": true,
                    "chat_id": entry.key(),
                    "run_id": entry.run_id,
                    "workspace_path": entry.workspace_path,
                    "started_at": entry.started_at,
                })
            })
            .collect();
        out.sort_by(|left, right| {
            left.get("started_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(
                    right
                        .get("started_at")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                )
        });
        out
    }

    pub fn steer(&self, chat_id: &str, input: RunInput) -> bool {
        let Some(handle) = self.runs.get(chat_id) else {
            return false;
        };
        handle.steering.lock().unwrap().push_back(input);
        true
    }

    pub fn follow_up(&self, chat_id: &str, input: RunInput) -> bool {
        let Some(handle) = self.runs.get(chat_id) else {
            return false;
        };
        handle.follow_up.lock().unwrap().push_back(input);
        true
    }

    /// Send a lifecycle event on the live chat's feed. Returns false when no
    /// run is live; the durable inbox row and listing remain the source.
    /// Subscribes to the process-wide event tap (global `/api/event`
    /// feed). Volatile: lagging receivers skip events.
    pub fn subscribe_global(&self) -> broadcast::Receiver<ServerEvent> {
        self.global_tx.subscribe()
    }

    pub fn emit(&self, chat_id: &str, event: ServerEvent) -> bool {
        let Some(handle) = self.runs.get(chat_id) else {
            return false;
        };
        handle.tx.send(event).is_ok()
    }

    pub fn inbox_counts(&self, chat_id: &str) -> Value {
        let Some(handle) = self.runs.get(chat_id) else {
            return json!({"steering": 0, "follow_up": 0});
        };
        json!({
            "steering": handle.steering.lock().unwrap().len(),
            "follow_up": handle.follow_up.lock().unwrap().len(),
        })
    }

    pub fn cancel(&self, chat_id: &str) -> bool {
        let Some(handle) = self.runs.get(chat_id) else {
            return false;
        };
        handle.cancel.cancel();
        true
    }

    /// Stops new admissions and cancels every claimed run. Returns the number
    /// signalled so shutdown can log whether it actually interrupted work.
    pub fn cancel_all(&self) -> usize {
        self.shutting_down.store(true, Ordering::SeqCst);
        let mut cancelled = 0;
        for handle in self.runs.iter() {
            handle.cancel.cancel();
            cancelled += 1;
        }
        cancelled
    }

    pub fn subscribe(&self, chat_id: &str) -> Option<broadcast::Receiver<ServerEvent>> {
        self.runs.get(chat_id).map(|handle| handle.tx.subscribe())
    }

    /// Subscribe and capture the run metadata atomically. The receiver
    /// registered at admission is consumed first, so events emitted before the
    /// client connected are replayed; a later attach gets a fresh live view and
    /// relies on durable replay for the gap.
    pub fn attach(&self, chat_id: &str) -> Option<RunAttachment> {
        self.runs.get(chat_id).map(|handle| {
            let receiver = handle
                .initial
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
                .unwrap_or_else(|| handle.tx.subscribe());
            RunAttachment {
                run_id: handle.run_id.clone(),
                receiver,
            }
        })
    }

    pub fn run_id(&self, chat_id: &str) -> Option<String> {
        self.runs.get(chat_id).map(|handle| handle.run_id.clone())
    }

    pub fn state(&self, chat_id: Option<&str>) -> Option<Value> {
        if let Some(chat_id) = chat_id {
            if let Some(handle) = self.runs.get(chat_id)
                && let Some(snapshot) = handle.latest.lock().ok().and_then(|guard| guard.clone())
                && let Ok(value) = serde_json::to_value(snapshot)
            {
                return Some(value);
            }
            return self.last_state.get(chat_id).map(|value| value.clone());
        }
        self.last_state
            .iter()
            .next()
            .map(|entry| entry.value().clone())
    }

    pub fn active(&self, chat_id: Option<&str>) -> Value {
        if let Some(chat_id) = chat_id {
            if let Some(handle) = self.runs.get(chat_id) {
                return json!({
                    "running": true,
                    "workspace_path": handle.workspace_path,
                    "chat_id": chat_id,
                    "run_id": handle.run_id,
                    "started_at": handle.started_at,
                });
            }
        } else if let Some(entry) = self.runs.iter().next() {
            return json!({
                "running": true,
                "workspace_path": entry.workspace_path,
                "chat_id": entry.key(),
                "started_at": entry.started_at,
            });
        }

        json!({
            "running": false,
            "workspace_path": "",
            "chat_id": chat_id.unwrap_or(""),
            "started_at": "",
        })
    }

    pub fn cached_state_count(&self) -> usize {
        self.last_state.len()
    }

    pub fn has_cached_state(&self, chat_id: &str) -> bool {
        self.last_state.contains_key(chat_id)
    }
}

/// Parse `STARK_MAX_CONCURRENT_RUNS`. Missing, empty or invalid values use the
/// default; `0` explicitly means "no cap".
pub fn parse_max_runs(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_RUNS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::MemoryCommandLedger;

    fn run_manager() -> RunManager {
        RunManager::with_limit(DEFAULT_MAX_RUNS, Arc::new(MemoryCommandLedger::new()))
    }

    fn claim(runs: &RunManager, chat_id: &str) -> Result<(), ClaimError> {
        let (tx, _keep) = broadcast::channel(8);
        runs.claim(
            chat_id,
            RunClaim {
                run_id: format!("run-{chat_id}"),
                latest: Arc::new(Mutex::new(None)),
                cancel: CancellationToken::new(),
                tx,
                steering: Arc::new(Mutex::new(VecDeque::new())),
                follow_up: Arc::new(Mutex::new(VecDeque::new())),
                workspace_path: "C:/workspace".to_string(),
                command: None,
            },
        )
    }

    fn receipt(run_id: &str) -> AdmissionReceipt {
        AdmissionReceipt {
            chat_id: "chat-a".to_string(),
            run_id: run_id.to_string(),
            after_seq: 7,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        }
    }

    fn command_claim(fingerprint: u64, receipt: AdmissionReceipt) -> CommandClaim {
        CommandClaim {
            id: "cmd-1".to_string(),
            fingerprint,
            receipt,
        }
    }

    fn claim_with_command(runs: &RunManager, command: CommandClaim) -> Result<(), ClaimError> {
        let (tx, _keep) = broadcast::channel(8);
        runs.claim(
            "chat-a",
            RunClaim {
                run_id: command.receipt.run_id.clone(),
                latest: Arc::new(Mutex::new(None)),
                cancel: CancellationToken::new(),
                tx,
                steering: Arc::new(Mutex::new(VecDeque::new())),
                follow_up: Arc::new(Mutex::new(VecDeque::new())),
                workspace_path: "C:/workspace".to_string(),
                command: Some(command),
            },
        )
    }

    #[test]
    fn admission_buffers_events_before_the_client_attaches() {
        let runs = run_manager();
        let (tx, _keep) = broadcast::channel(8);
        runs.claim(
            "chat-a",
            RunClaim {
                run_id: "run-a".to_string(),
                latest: Arc::new(Mutex::new(None)),
                cancel: CancellationToken::new(),
                tx: tx.clone(),
                steering: Arc::new(Mutex::new(VecDeque::new())),
                follow_up: Arc::new(Mutex::new(VecDeque::new())),
                workspace_path: "C:/workspace".to_string(),
                command: None,
            },
        )
        .unwrap();
        tx.send(ServerEvent::new(
            "delta",
            json!({"kind": "text", "text": "hello"}),
        ))
        .unwrap();
        let mut attachment = runs.attach("chat-a").expect("run is live");
        assert_eq!(attachment.run_id, "run-a");
        let event = attachment.receiver.try_recv().expect("buffered event");
        assert_eq!(event.event, "delta");
        let mut second = runs.attach("chat-a").expect("run is live");
        assert!(second.receiver.try_recv().is_err());
    }

    #[test]
    fn a_retried_command_replays_the_original_admission() {
        let runs = run_manager();
        let original = receipt("run-1");
        assert_eq!(
            claim_with_command(&runs, command_claim(11, original.clone())),
            Ok(())
        );
        assert_eq!(
            claim_with_command(&runs, command_claim(11, receipt("run-2"))),
            Err(ClaimError::Replay(Box::new(original.clone())))
        );
        // Production marks the command admitted when the run future is live.
        runs.admit_command("chat-a", "cmd-1").unwrap();
        // The record outlives the run, so a retry after completion is still a replay.
        runs.finish("chat-a", None);
        assert_eq!(
            claim_with_command(&runs, command_claim(11, receipt("run-3"))),
            Err(ClaimError::Replay(Box::new(original)))
        );
    }

    #[test]
    fn reusing_a_command_id_with_a_different_payload_is_refused() {
        let runs = run_manager();
        assert_eq!(
            claim_with_command(&runs, command_claim(11, receipt("run-1"))),
            Ok(())
        );
        assert_eq!(
            claim_with_command(&runs, command_claim(12, receipt("run-2"))),
            Err(ClaimError::CommandMismatch)
        );
    }

    #[test]
    fn early_command_lookup_returns_the_stored_admission() {
        let runs = run_manager();
        let original = receipt("run-1");
        claim_with_command(&runs, command_claim(11, original.clone())).unwrap();
        assert_eq!(
            runs.replay_command("chat-a", "cmd-1", 11),
            Some(Ok(original))
        );
        assert_eq!(
            runs.replay_command("chat-a", "cmd-1", 12),
            Some(Err(ClaimError::CommandMismatch))
        );
        assert!(runs.replay_command("chat-a", "cmd-other", 11).is_none());
    }

    #[test]
    fn command_ids_survive_a_manager_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_ledger.json");
        let original = receipt("run-1");
        {
            let runs = RunManager::with_limit(
                DEFAULT_MAX_RUNS,
                Arc::new(crate::ledger::FileCommandLedger::open(&path).unwrap()),
            );
            claim_with_command(&runs, command_claim(11, original.clone())).unwrap();
        }
        let reopened = RunManager::with_limit(
            DEFAULT_MAX_RUNS,
            Arc::new(crate::ledger::FileCommandLedger::open(&path).unwrap()),
        );
        // A pending command with no live run is resumable, not a replay of a
        // run id that never existed.
        assert!(reopened.replay_command("chat-a", "cmd-1", 11).is_none());
        assert!(
            claim_with_command(&reopened, command_claim(11, original)).is_ok(),
            "a pending command can be admitted again after a restart"
        );
    }

    #[test]
    fn run_admission_enforces_the_global_cap_and_releases_on_finish() {
        let runs = RunManager::with_limit(1, Arc::new(MemoryCommandLedger::new()));
        assert_eq!(claim(&runs, "chat-a"), Ok(()));
        assert_eq!(claim(&runs, "chat-a"), Err(ClaimError::AlreadyRunning));
        assert_eq!(claim(&runs, "chat-b"), Err(ClaimError::Limit { max: 1 }));
        runs.finish("chat-a", None);
        assert_eq!(claim(&runs, "chat-b"), Ok(()));
    }

    #[test]
    fn zero_limit_means_unlimited() {
        let runs = RunManager::with_limit(0, Arc::new(MemoryCommandLedger::new()));
        assert_eq!(claim(&runs, "chat-a"), Ok(()));
        assert_eq!(claim(&runs, "chat-b"), Ok(()));
        assert_eq!(runs.running_count(), 2);
    }

    #[test]
    fn cancel_all_signals_every_claimed_run() {
        let runs = run_manager();
        let first = CancellationToken::new();
        let second = CancellationToken::new();
        for (chat, cancel) in [("chat-a", first.clone()), ("chat-b", second.clone())] {
            let (tx, _keep) = broadcast::channel(8);
            runs.claim(
                chat,
                RunClaim {
                    run_id: format!("run-{chat}"),
                    latest: Arc::new(Mutex::new(None)),
                    cancel,
                    tx,
                    steering: Arc::new(Mutex::new(VecDeque::new())),
                    follow_up: Arc::new(Mutex::new(VecDeque::new())),
                    workspace_path: "C:/workspace".to_string(),
                    command: None,
                },
            )
            .unwrap();
        }
        assert_eq!(runs.cancel_all(), 2);
        assert!(first.is_cancelled());
        assert!(second.is_cancelled());
    }

    #[test]
    fn shutdown_closes_admission() {
        let runs = run_manager();
        assert_eq!(runs.cancel_all(), 0);
        assert_eq!(claim(&runs, "late-chat"), Err(ClaimError::ShuttingDown));
    }

    #[test]
    fn last_state_is_capped_and_forgettable() {
        let runs = run_manager();
        for index in 0..MAX_CACHED_STATES + 1 {
            runs.finish(&format!("chat-{index}"), Some(AppState::default()));
        }
        assert_eq!(runs.cached_state_count(), MAX_CACHED_STATES);
        assert!(!runs.has_cached_state("chat-0"));
        assert!(runs.has_cached_state("chat-1"));
        assert!(
            runs.state(Some("chat-0")).is_none(),
            "an evicted chat has no cached state"
        );
        runs.forget(&format!("chat-{}", MAX_CACHED_STATES));
        assert_eq!(runs.cached_state_count(), MAX_CACHED_STATES - 1);
    }

    #[test]
    fn max_runs_parsing_has_one_definition() {
        assert_eq!(parse_max_runs(None), DEFAULT_MAX_RUNS);
        assert_eq!(parse_max_runs(Some("")), DEFAULT_MAX_RUNS);
        assert_eq!(parse_max_runs(Some("3")), 3);
        assert_eq!(parse_max_runs(Some("0")), 0);
        assert_eq!(parse_max_runs(Some("nope")), DEFAULT_MAX_RUNS);
    }
}
