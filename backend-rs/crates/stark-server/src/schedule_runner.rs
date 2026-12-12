//! Automation dispatcher — a port of the run semantics in upstream
//! `packages/core/src/automation.ts`: due selection, prompt admission
//! (with coalescing), shell and code actions, subagent children,
//! expiry/late/failure outcomes, and run-count-guarded settlement.
//! Event triggers are deferred (they need long-lived MCP event
//! streams); leader election is unnecessary in Stark's single
//! process (the queued-claim + startup recovery covers it).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/automation.ts):
//! code actions run through the regular `execute` dispatch (no
//! creation-time AST tool authorization; the runtime catalog ACL
//! enforces scope instead), and `lastOutput` for code sends is a
//! short delivery summary rather than upstream's target/log line.

use super::*;

use std::sync::Arc as StdArc;
use tokio::sync::Semaphore;

const LATE_AFTER_MS: i64 = 60_000;

pub(crate) async fn schedule_loop(state: ServerState, shutdown: CancellationToken) {
    let store = match ScheduleStore::open(&state.harness_root).await {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!("scheduler disabled: {error}");
            return;
        }
    };
    if let Ok(count) = store.recover_queued().await
        && count > 0
    {
        tracing::info!("recovered {count} queued schedule(s)");
    }
    let semaphore = StdArc::new(Semaphore::new(4));
    loop {
        if !sleep_or_shutdown(std::time::Duration::from_secs(15), &shutdown).await {
            break;
        }
        let due = match store.due(20).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("scheduler due query failed: {error}");
                continue;
            }
        };
        for record in due {
            // Claim: scheduled rows queue; paused rows are manual
            // run-now requests claimed by clearing the stamp.
            let claimed = if record.status == "paused" {
                store.claim_manual_run(&record.id).await.unwrap_or(false)
            } else {
                match store.mark_queued(&record.id).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!("scheduler mark queued failed: {error}");
                        false
                    }
                }
            };
            if !claimed {
                continue;
            }
            let permit = match semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return,
            };
            let task_state = state.clone();
            let task_store = store.clone();
            tokio::spawn(async move {
                let _permit = permit;
                run_schedule(&task_state, &task_store, record).await;
            });
        }
    }
}

fn workspace_of(state: &ServerState, record: &ScheduleRecord) -> PathBuf {
    if record.workspace_path.trim().is_empty() {
        state.harness_root.clone()
    } else {
        PathBuf::from(&record.workspace_path)
    }
}

fn outcome_for(record: &ScheduleRecord, now: chrono::DateTime<chrono::Utc>) -> &'static str {
    let due = stark_store::parse_schedule_time(&record.next_run_at)
        .map(|due| due.timestamp_millis())
        .unwrap_or(0);
    if now.timestamp_millis() - due >= LATE_AFTER_MS {
        "late"
    } else {
        "fired"
    }
}

async fn settle(
    store: &ScheduleStore,
    snapshot: &ScheduleRecord,
    outcome: &str,
    output: Option<String>,
    done: bool,
    state_json: Option<String>,
) {
    if let Err(error) = store
        .settle_run(snapshot, outcome, output, done, state_json)
        .await
    {
        tracing::warn!("scheduler settle failed for {}: {error}", snapshot.id);
    }
}

async fn run_schedule(state: &ServerState, store: &ScheduleStore, record: ScheduleRecord) {
    let now = chrono::Utc::now();
    // Expiry: a due fire past its expiry settles expired, never runs.
    if let Some(expires) = record
        .expires_at
        .as_deref()
        .and_then(stark_store::parse_schedule_time)
        && now > expires
    {
        settle(store, &record, "expired", None, true, None).await;
        return;
    }
    let action = record.action();
    match action
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("prompt")
    {
        "shell" => run_shell_action(state, store, &record, &action).await,
        "code" => run_code_action(state, store, &record, &action).await,
        _ => run_prompt_action(state, store, &record, &action, false).await,
    }
}

/// Builds the run target for a prompt delivery to `chat_id` under
/// `scope`, resolving model overrides like the legacy dispatcher.
async fn prompt_target(
    state: &ServerState,
    record: &ScheduleRecord,
    chat_id: &str,
    scope: &str,
    model_override: Option<&str>,
) -> Option<RunTarget> {
    let registry = agent_registry(state);
    let mut effective = registry.get(scope).cloned()?;
    let model = state
        .config
        .resolve_model(&effective.provider, model_override.unwrap_or(&record.model))
        .map(|(_, model)| model)
        .unwrap_or_else(|_| effective.model.clone());
    effective.model = model.clone();
    let role = record
        .role
        .clone()
        .or_else(|| Some(effective.display.clone()));
    Some(RunTarget {
        chat_id: chat_id.to_string(),
        workspace_id: record.workspace_id.clone(),
        workspace: workspace_of(state, record),
        scope: scope.to_string(),
        role,
        model,
        temperature: record.temperature,
        depth: 0,
        agent_id: None,
        effective: Arc::new(effective),
    })
}

/// Delivers a prompt to a session or a fresh subagent child.
/// Returns the settle outcome word.
async fn deliver_prompt(
    state: &ServerState,
    record: &ScheduleRecord,
    to: Option<&Value>,
    prompt_text: &str,
    kind: &str,
    delivery: Delivery,
) -> &'static str {
    let run_no = record.run_count + 1;
    let target = match to.and_then(|to| to.get("subagent")).and_then(Value::as_str) {
        Some(agent) => {
            let agent = agent.to_string();
            let model_override = to
                .and_then(|to| to.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let child_id = format!("ses_{}_{run_no}", record.id);
            let model = model_override
                .clone()
                .unwrap_or_else(|| record.model.clone());
            let _ = state
                .store
                .ensure_chat(
                    &child_id,
                    &record.workspace_id,
                    &record.workspace_path,
                    &model,
                    prompt_text,
                )
                .await;
            let _ = state
                .store
                .set_parent_chat(&child_id, &record.chat_id, &record.workspace_id)
                .await;
            let _ = state.store.set_chat_agent(&child_id, &agent).await;
            match prompt_target(state, record, &child_id, &agent, model_override.as_deref()).await {
                Some(target) => target,
                None => return "failed",
            }
        }
        None => {
            let session = to
                .and_then(|to| to.get("session"))
                .and_then(Value::as_str)
                .unwrap_or(&record.chat_id)
                .to_string();
            match prompt_target(state, record, &session, &record.scope, None).await {
                Some(target) => target,
                None => return "failed",
            }
        }
    };
    let input = RunInput {
        id: format!(
            "schedule-{}-{}",
            record.id,
            record.next_run_at.replace([':', '.', '+'], "-")
        ),
        text: prompt_text.to_string(),
    };
    let metadata = json!({
        "schedule_id": record.id,
        "automation": {"id": record.id, "name": record.name, "run": run_no},
        "workspace_id": record.workspace_id,
        "workspace_path": record.workspace_path,
        "agent": record.scope,
        "model": record.model,
        "temperature": record.temperature,
        "role": record.role,
    });
    match enqueue_follow_up(state, &target, input, kind, delivery, metadata).await {
        FollowUpOutcome::Admitted | FollowUpOutcome::Attached => {
            outcome_for(record, chrono::Utc::now())
        }
        // Deterministic row already exists: identical timer prompt
        // still pending — coalesced (upstream semantics).
        FollowUpOutcome::Queued => "skipped",
        FollowUpOutcome::Stopped => "stopped",
        FollowUpOutcome::Rejected => "failed",
    }
}

async fn run_prompt_action(
    state: &ServerState,
    store: &ScheduleStore,
    record: &ScheduleRecord,
    action: &Value,
    _from_code: bool,
) {
    let to = action.get("to");
    let prompt_text = action
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or(&record.prompt)
        .to_string();
    let outcome = deliver_prompt(state, record, to, &prompt_text, "prompt", Delivery::Queue).await;
    if outcome == "stopped" {
        if record.status == "paused" {
            let _ = store.run_now(&record.id).await;
        } else {
            let _ = store.release_queued(&record.id).await;
        }
        return;
    }
    if outcome == "failed" {
        // Missing agent gets the legacy error message in the chat.
        if agent_registry(state).get(&record.scope).is_none()
            && to.and_then(|t| t.get("subagent")).is_none()
        {
            let _ = state
                .store
                .append_message(
                    &record.chat_id,
                    "error",
                    &format!(
                        "Scheduled run skipped: agent '{}' no longer exists.",
                        record.scope
                    ),
                    false,
                )
                .await;
        }
        if record.status == "paused" {
            // Manual run-now admission failure: keep the run request
            // for the next tick instead of settling a failure count.
            let _ = store.run_now(&record.id).await;
            return;
        }
    }
    settle(store, record, outcome, None, false, None).await;
}

async fn run_shell_action(
    state: &ServerState,
    store: &ScheduleStore,
    record: &ScheduleRecord,
    action: &Value,
) {
    let command = action
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let timeout_ms = record
        .timeout
        .as_deref()
        .and_then(stark_store::parse_duration_ms)
        .filter(|ms| *ms > 0);
    let created = state
        .shells
        .create(stark_tools::shell::CreateShellInput {
            command: command.clone(),
            cwd: workspace_of(state, record),
            timeout_ms: timeout_ms.unwrap_or(0),
            shell_program: None,
            compat: true,
            env_extra: Vec::new(),
            metadata: json!({"automation_id": record.id}),
            tool_call: None,
            session_id: Some(record.chat_id.clone()),
            call_id: None,
            retain: false,
        })
        .await;
    let shell = match created {
        Ok(shell) => shell,
        Err(error) => {
            settle(
                store,
                record,
                "failed",
                Some(error.to_string()),
                false,
                None,
            )
            .await;
            return;
        }
    };
    let settled_result: Result<stark_store::shells::ShellRecord, String> = match timeout_ms {
        Some(ms) => tokio::time::timeout(
            std::time::Duration::from_millis(ms as u64),
            state.shells.wait(&shell.id),
        )
        .await
        .map_err(|_| "timeout".to_string())
        .and_then(|r| r.map_err(|e| e.to_string())),
        None => state
            .shells
            .wait(&shell.id)
            .await
            .map_err(|e| e.to_string()),
    };
    let settled = match settled_result {
        Ok(record_shell) => record_shell,
        Err(error) if error == "timeout" => {
            let _ = state.shells.stop(&shell.id, "timeout").await;
            settle(
                store,
                record,
                "failed",
                Some(format!(
                    "Timed out after {}",
                    record.timeout.as_deref().unwrap_or("?")
                )),
                false,
                None,
            )
            .await;
            return;
        }
        Err(error) => {
            settle(store, record, "failed", Some(error), false, None).await;
            return;
        }
    };
    let capture = state
        .shells
        .result(&settled, Some(0))
        .await
        .ok()
        .and_then(|result| result.capture)
        .map(|capture| capture.output)
        .unwrap_or_default();
    let failed = settled.status == "killed" || settled.exit.is_some_and(|code| code != 0);
    let outcome = if failed {
        "failed"
    } else {
        outcome_for(record, chrono::Utc::now())
    };
    settle(store, record, outcome, Some(capture), false, None).await;
}

async fn run_code_action(
    state: &ServerState,
    store: &ScheduleStore,
    record: &ScheduleRecord,
    action: &Value,
) {
    let code = action
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state_value: Value = record
        .state_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null);
    let input = json!({
        "state": state_value,
        "now": chrono::Utc::now().timestamp_millis(),
        "runs": record.run_count,
        "args": action.get("args").cloned().unwrap_or(Value::Null),
    });
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = stark_tools::ToolContext::new(
        workspace_of(state, record),
        record.chat_id.clone(),
        state.questions.clone(),
    )
    .with_harness_root(state.harness_root.clone())
    .with_scope(record.scope.clone())
    .with_cancel(cancel.clone());
    let timeout = record
        .timeout
        .as_deref()
        .and_then(stark_store::parse_duration_ms)
        .filter(|ms| *ms > 0);
    let execute_args = json!({"code": code, "input": input});
    let dispatch_fut = stark_tools::dispatch("execute", &execute_args, &ctx);
    let outcome = match timeout {
        Some(ms) => {
            match tokio::time::timeout(std::time::Duration::from_millis(ms as u64), dispatch_fut)
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    cancel.cancel();
                    settle(
                        store,
                        record,
                        "failed",
                        Some(format!(
                            "Timed out after {}",
                            record.timeout.as_deref().unwrap_or("?")
                        )),
                        false,
                        None,
                    )
                    .await;
                    return;
                }
            }
        }
        None => dispatch_fut.await,
    };
    if outcome.is_error {
        settle(
            store,
            record,
            "failed",
            Some(outcome.content.clone()),
            false,
            None,
        )
        .await;
        return;
    }
    // Decode CodeResult: null/empty = no-op; object keys ⊆ {state, done, send}.
    let text = outcome.content.trim();
    let parsed: Value = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(text).unwrap_or(Value::Null)
    };
    if parsed.is_null() {
        settle(
            store,
            record,
            outcome_for(record, chrono::Utc::now()),
            None,
            false,
            None,
        )
        .await;
        return;
    }
    let Some(object) = parsed.as_object() else {
        settle(
            store,
            record,
            "failed",
            Some("code returned a non-object result".to_string()),
            false,
            None,
        )
        .await;
        return;
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "state" | "done" | "send"))
    {
        settle(
            store,
            record,
            "failed",
            Some("code returned unknown fields".to_string()),
            false,
            None,
        )
        .await;
        return;
    }
    let done = object.get("done").and_then(Value::as_bool).unwrap_or(false);
    let new_state = object.get("state").map(|state| state.to_string());
    // Validate + deliver send BEFORE committing state/done (upstream:
    // a rejected send commits neither).
    let mut last_output: Option<String> = None;
    if let Some(send) = object.get("send") {
        let prompt = send.get("prompt").and_then(Value::as_str).unwrap_or("");
        if prompt.trim().is_empty() {
            settle(
                store,
                record,
                "failed",
                Some("code send requires a non-empty prompt".to_string()),
                false,
                None,
            )
            .await;
            return;
        }
        let to = send.get("to");
        let outcome_word =
            deliver_prompt(state, record, to, prompt, "synthetic", Delivery::Steer).await;
        if outcome_word == "failed" {
            settle(
                store,
                record,
                "failed",
                Some("code send could not be delivered".to_string()),
                false,
                None,
            )
            .await;
            return;
        }
        last_output = Some(format!("send delivered ({outcome_word})"));
    }
    settle(
        store,
        record,
        outcome_for(record, chrono::Utc::now()),
        last_output,
        done,
        new_state,
    )
    .await;
}
