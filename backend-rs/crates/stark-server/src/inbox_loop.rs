//! Durable session-inbox dispatcher.
//!
//! One tick finds a chat with a queued prompt or notice and no live run, then
//! starts a run from the oldest row. The row is already durable, so a full run
//! cap or a crash simply leaves it for the next tick.

use std::time::Duration;

use serde_json::Value;
use stark_contract::RunCommand;
use tokio_util::sync::CancellationToken;

use crate::{RunTarget, ServerState, StartRunError, canvas_target, sleep_or_shutdown, start_run};

pub(crate) async fn inbox_loop(state: ServerState, shutdown: CancellationToken) {
    if let Ok(count) = state.store.recover_inputs().await
        && count > 0
    {
        tracing::info!("recovered {count} delivering inbox row(s)");
    }
    loop {
        if !sleep_or_shutdown(Duration::from_secs(1), &shutdown).await {
            break;
        }
        let chats = match state.store.pending_input_chats(16).await {
            Ok(chats) => chats,
            Err(error) => {
                tracing::warn!("inbox pending query failed: {error}");
                continue;
            }
        };
        for chat_id in chats {
            if state.runs.is_running(&chat_id) {
                continue;
            }
            let Some(input) = state.store.next_input(&chat_id).await.ok().flatten() else {
                continue;
            };
            let Some(chat) = state.store.get_chat(&chat_id).await.ok().flatten() else {
                let _ = state.store.cancel_input(&input.id).await;
                continue;
            };
            let target = match canvas_target(&state, &chat) {
                Ok(target) => target,
                Err(error) => {
                    tracing::warn!(chat_id = %chat_id, "inbox target invalid: {error}");
                    let _ = state.store.cancel_input(&input.id).await;
                    let _ = state
                        .store
                        .append_message(
                            &chat_id,
                            "error",
                            &format!("Queued prompt could not start: {error}"),
                            false,
                        )
                        .await;
                    continue;
                }
            };
            if !state
                .store
                .claim_input(&input.id, "inbox")
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let command = command_from_input(&chat_id, &input, &target);
            match start_run(&state, command).await {
                Ok(receipt) => {
                    if let Some(command_id) = input.command_id.as_deref() {
                        let _ = state.runs.admit_command(&chat_id, command_id);
                    }
                    tracing::info!(
                        chat_id = %chat_id,
                        inbox_id = %input.id,
                        run_id = %receipt.run_id,
                        "inbox started a run"
                    );
                }
                Err(StartRunError::AlreadyRunning { .. }) => {
                    let _ = state.store.release_input(&input.id).await;
                }
                Err(StartRunError::Http(status, body)) if status == 429 || status == 503 => {
                    let _ = state.store.release_input(&input.id).await;
                    tracing::debug!("inbox waiting for admission: {body}");
                }
                Err(error) => {
                    let (status, body) = error.into_http();
                    let _ = state.store.cancel_input(&input.id).await;
                    let _ = state
                        .store
                        .append_message(
                            &chat_id,
                            "error",
                            &format!(
                                "Queued prompt could not start: {}",
                                body["error"].as_str().unwrap_or("unknown error")
                            ),
                            false,
                        )
                        .await;
                    tracing::warn!(chat_id = %chat_id, "inbox start failed ({status}): {}", body["error"]);
                }
            }
        }
    }
}

fn command_from_input(
    chat_id: &str,
    input: &stark_store::InboxRecord,
    target: &RunTarget,
) -> RunCommand {
    let metadata = &input.metadata;
    RunCommand {
        prompt: input.body.clone(),
        model: non_empty(&metadata["model"]).unwrap_or_else(|| target.model.clone()),
        temperature: metadata["temperature"].as_f64().unwrap_or(0.7),
        workspace_path: non_empty(&metadata["workspace_path"])
            .unwrap_or_else(|| target.workspace.to_string_lossy().to_string()),
        workspace_id: non_empty(&metadata["workspace_id"])
            .unwrap_or_else(|| target.workspace_id.clone()),
        chat_id: chat_id.to_string(),
        attachments: metadata["attachments"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        workspace_kind: string_field(metadata, "workspace_kind"),
        agent: non_empty(&metadata["agent"]).unwrap_or_else(|| target.scope.clone()),
        // The original command ledger entry is settled after the run starts;
        // replaying it here would hit the idempotent receipt instead of
        // starting the resumed run.
        command_id: None,
        id: Some(input.id.clone()),
        delivery: None,
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_string()
}

fn non_empty(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}
