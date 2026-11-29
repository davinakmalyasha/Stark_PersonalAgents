//! Terminal lifecycle for one admitted run.
//!
//! Every run kind must finish in the same order:
//!
//! ```text
//! persist terminal agent status
//!   -> cache final AppState / release the live run
//!   -> emit `done` exactly once
//!   -> notify projections (canvas, …)
//! ```
//!
//! Transport supplies the run future and two side-effect callbacks; this module
//! owns the ordering so chat, agent, group and scheduled runs cannot drift.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stark_protocol::{AppState, ServerEvent};
use tokio::sync::broadcast;

use crate::runs::RunManager;

/// Terminal status carried by the `done` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Complete,
    Error,
    Aborted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Error => "error",
            Self::Aborted => "aborted",
        }
    }
}

/// Everything the terminal path needs, computed once from the run result and
/// the last live `AppState`.
#[derive(Debug, Clone)]
pub struct RunTerminal {
    pub status: RunStatus,
    pub error: Option<String>,
    pub report: String,
    pub usage: Value,
    pub final_state: Option<AppState>,
}

impl RunTerminal {
    /// Derive the terminal facts exactly as the server has always done:
    /// an error wins, then `active_node == "aborted"`, otherwise complete.
    pub fn from_result<E: ToString>(result: &Result<(), E>, final_state: Option<AppState>) -> Self {
        let error = result.as_ref().err().map(ToString::to_string);
        let status = if error.is_some() {
            RunStatus::Error
        } else if final_state
            .as_ref()
            .is_some_and(|state| state.active_node == "aborted")
        {
            RunStatus::Aborted
        } else {
            RunStatus::Complete
        };
        let report = final_state
            .as_ref()
            .and_then(|state| state.outputs.get("agent_report"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = final_state
            .as_ref()
            .map(|state| serde_json::to_value(&state.token_usage).unwrap_or_else(|_| json!({})))
            .unwrap_or_else(|| json!({}));
        Self {
            status,
            error,
            report,
            usage,
            final_state,
        }
    }

    /// Exact `done` payload: `{"status": …, "error": …}` with a null error on
    /// success.
    pub fn done_payload(&self) -> Value {
        json!({"status": self.status.as_str(), "error": self.error})
    }
}

type PersistFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Owns the post-run sequence for one admitted chat.
pub struct RunSupervisor {
    manager: Arc<RunManager>,
    chat_id: String,
    tx: broadcast::Sender<ServerEvent>,
}

impl RunSupervisor {
    pub fn new(
        manager: Arc<RunManager>,
        chat_id: impl Into<String>,
        tx: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self {
            manager,
            chat_id: chat_id.into(),
            tx,
        }
    }

    /// Await `run`, then finish it in the canonical order.
    ///
    /// `persist` must finish writing the terminal agent status before `done`
    /// is emitted; `notify` runs after `done` and must not block.
    pub fn spawn<F, E, P, N>(
        self,
        run: F,
        latest: Arc<Mutex<Option<AppState>>>,
        persist: P,
        notify: N,
    ) where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: ToString + Send + 'static,
        P: FnOnce(RunTerminal) -> PersistFuture + Send + 'static,
        N: FnOnce(RunTerminal) + Send + 'static,
    {
        tokio::spawn(async move {
            let result = run.await;
            let final_state = latest.lock().ok().and_then(|guard| guard.clone());
            let terminal = RunTerminal::from_result(&result, final_state);

            // Persist before the client sees `done`; otherwise the agent tree
            // polls and still shows `running`.
            persist(terminal.clone()).await;
            self.manager
                .finish(&self.chat_id, terminal.final_state.clone());
            let _ = self
                .tx
                .send(ServerEvent::new("done", terminal.done_payload()));
            notify(terminal);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::MemoryCommandLedger;
    use crate::runs::{RunClaim, RunManager};
    use std::collections::VecDeque;
    use tokio_util::sync::CancellationToken;

    fn manager() -> Arc<RunManager> {
        Arc::new(RunManager::with_limit(
            10,
            Arc::new(MemoryCommandLedger::new()),
        ))
    }

    fn claim(
        manager: &RunManager,
        chat_id: &str,
    ) -> (
        broadcast::Sender<ServerEvent>,
        broadcast::Receiver<ServerEvent>,
    ) {
        let (tx, _keep) = broadcast::channel(8);
        manager
            .claim(
                chat_id,
                RunClaim {
                    run_id: "run-1".to_string(),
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
        let events = manager.subscribe(chat_id).unwrap();
        (tx, events)
    }

    fn state_with(node: &str, report: &str) -> AppState {
        let mut state = AppState {
            active_node: node.to_string(),
            outputs: json!({"agent_report": report}),
            ..AppState::default()
        };
        state.token_usage.total_input_tokens = 12;
        state
    }

    #[tokio::test]
    async fn terminal_path_persists_then_dones_then_notifies_exactly_once() {
        let manager = manager();
        let (tx, mut events) = claim(&manager, "chat-a");
        let latest = Arc::new(Mutex::new(Some(state_with("agent", "done"))));
        let order = Arc::new(Mutex::new(Vec::new()));

        let persist_order = order.clone();
        let notify_order = order.clone();
        RunSupervisor::new(manager.clone(), "chat-a", tx).spawn(
            async { Ok::<(), String>(()) },
            latest,
            move |terminal| {
                persist_order.lock().unwrap().push("persist");
                assert_eq!(terminal.status, RunStatus::Complete);
                Box::pin(async {})
            },
            move |terminal| {
                notify_order.lock().unwrap().push("notify");
                assert_eq!(terminal.report, "done");
            },
        );

        let event = events.recv().await.expect("done event");
        assert_eq!(event.event, "done");
        assert_eq!(event.data["status"], "complete");
        assert_eq!(event.data["error"], Value::Null);
        assert!(!manager.is_running("chat-a"));

        for _ in 0..100 {
            if order.lock().unwrap().len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(*order.lock().unwrap(), vec!["persist", "notify"]);
    }

    #[test]
    fn an_error_wins_over_aborted_state() {
        let terminal = RunTerminal::from_result(
            &Err::<(), _>("pipeline blew up"),
            Some(state_with("aborted", "")),
        );
        assert_eq!(terminal.status, RunStatus::Error);
        assert_eq!(terminal.error.as_deref(), Some("pipeline blew up"));
        assert_eq!(terminal.done_payload()["status"], "error");
    }

    #[test]
    fn an_aborted_state_settles_as_aborted() {
        let terminal =
            RunTerminal::from_result(&Ok::<(), String>(()), Some(state_with("aborted", "")));
        assert_eq!(terminal.status, RunStatus::Aborted);
        assert_eq!(terminal.done_payload()["status"], "aborted");
    }

    #[test]
    fn missing_state_is_a_complete_run_with_empty_report() {
        let terminal = RunTerminal::from_result(&Ok::<(), String>(()), None);
        assert_eq!(terminal.status, RunStatus::Complete);
        assert!(terminal.report.is_empty());
        assert_eq!(terminal.usage, json!({}));
    }
}
