//! Durable agent supervisor.
//!
//! The mailbox row is the unit of work. One tick claims an agent, leases its
//! unconsumed messages for the run id, runs one turn, and records the terminal
//! result and acknowledgement together. A crash leaves the lease to expire, so
//! the next tick (or the next process) can retry instead of losing the message.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stark_contract::{Delivery, RunInput, ServerEvent};
use stark_core::{RunContext, run_agent};
use stark_orchestration::RunClaim;
use stark_store::{AgentRecord, AgentStore};
use stark_tools::Checkpoint;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::{
    RUN_EVENT_CAPACITY, RunTarget, ServerState, agent_registry, enqueue_follow_up, job_hook,
    sleep_or_shutdown, spawn_canvas_notification,
};

pub(crate) async fn agent_loop(state: ServerState, shutdown: CancellationToken) {
    let store = match AgentStore::open(&state.harness_root).await {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!("durable agents disabled: {error}");
            return;
        }
    };
    if let Ok(count) = store.recover_running().await
        && count > 0
    {
        tracing::info!("recovered {count} interrupted agent(s)");
        // The rollout file is never mutated here. An unfinished TurnStarted
        // without a matching TurnComplete/TurnAborted is the interruption
        // signal; resume derives it on read.
    }
    if let Ok(agents) = store.list(None).await {
        for note in stark_core::worktree::gc(&state.harness_root, &agents) {
            tracing::info!("worktree gc: {note}");
        }
    }
    loop {
        if !sleep_or_shutdown(std::time::Duration::from_secs(1), &shutdown).await {
            break;
        }
        let due = match store.pending_trigger(8).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("agent mailbox query failed: {error}");
                continue;
            }
        };
        for agent in due {
            if !store.claim(&agent.id).await.unwrap_or(false) {
                continue;
            }
            if !spawn_agent_run(state.clone(), store.clone(), agent.clone()).await {
                let _ = store.requeue(&agent.id).await;
            }
        }
    }
}

async fn agent_target(state: &ServerState, agent: &AgentRecord) -> Result<RunTarget, String> {
    let mut workspace_path = state
        .store
        .chat_workspace_path(&agent.chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    // An isolated agent runs in its worktree, not the parent workspace.
    if !agent.worktree_path.trim().is_empty() {
        let subdir = agent.workspace_subdir.trim().trim_matches('/');
        if subdir.is_empty() {
            workspace_path = agent.worktree_path.clone();
        } else {
            workspace_path = format!("{}/{}", agent.worktree_path.trim_end_matches('/'), subdir);
        }
    }
    let workspace = if workspace_path.trim().is_empty() {
        state.harness_root.clone()
    } else {
        PathBuf::from(workspace_path)
    };
    // Stored agents may carry a legacy alias ("coder", "dev", "frontend"), or
    // a custom key. Resolve through the one registry.
    let registry = agent_registry(state);
    let mut effective = registry
        .get(&agent.scope)
        .cloned()
        .ok_or_else(|| format!("agent '{}' no longer exists", agent.scope))?;
    let scope = effective.key.clone();
    // The child's session row carries the active model (agent default,
    // inherited parent model, or explicit override). Apply it when it still
    // resolves, otherwise keep the agent's configured model.
    let chat_model = state
        .store
        .get_chat(&agent.chat_id)
        .await
        .ok()
        .flatten()
        .and_then(|chat| {
            chat.get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|model| !model.trim().is_empty())
        .or_else(|| (!agent.model.trim().is_empty()).then(|| agent.model.clone()));
    let model = chat_model
        .as_deref()
        .and_then(|requested| crate::apply_requested_model(state, &mut effective, requested))
        .unwrap_or_else(|| effective.model.clone());
    Ok(RunTarget {
        chat_id: agent.chat_id.clone(),
        workspace_id: agent.workspace_id.clone(),
        workspace,
        scope,
        role: (!agent.role.is_empty())
            .then(|| agent.role.clone())
            .or_else(|| Some(effective.display.clone())),
        model,
        temperature: 0.2,
        depth: agent.depth.max(0) as u32,
        agent_id: Some(agent.id.clone()),
        effective: Arc::new(effective),
    })
}

pub(crate) async fn spawn_agent_run(
    state: ServerState,
    store: AgentStore,
    agent: AgentRecord,
) -> bool {
    let target = match agent_target(&state, &agent).await {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!("agent {} target invalid: {error}", agent.id);
            let _ = store.set_status(&agent.id, "failed", false).await;
            return false;
        }
    };
    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    if state
        .runs
        .claim(
            &target.chat_id,
            RunClaim {
                run_id: run_id.clone(),
                latest: latest.clone(),
                cancel: cancel.clone(),
                tx: tx.clone(),
                steering: steering.clone(),
                follow_up: follow_up.clone(),
                workspace_path: target.workspace.to_string_lossy().to_string(),
                command: None,
            },
        )
        .is_err()
    {
        return false;
    }
    let messages = match store.lease_messages(&agent.id, &run_id, 20).await {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!("agent {} mailbox take failed: {error}", agent.id);
            state.runs.finish(&target.chat_id, None);
            return false;
        }
    };
    if messages.is_empty() {
        state.runs.finish(&target.chat_id, None);
        let _ = store.set_status(&agent.id, "idle", false).await;
        return false;
    }
    let message_ids: Vec<String> = messages
        .iter()
        .filter_map(|message| message["id"].as_str().map(str::to_string))
        .collect();
    let prompt = messages
        .iter()
        .map(|message| message["body"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n\n");
    let checkpoint = Checkpoint::begin_with_run_id(&target.chat_id, &target.workspace, run_id);
    let access = stark_core::FileAccess::from_str(&agent.access);
    let ctx = RunContext {
        group: None,
        chat_id: target.chat_id.clone(),
        workspace_id: target.workspace_id.clone(),
        workspace: target.workspace.clone(),
        role: target.role.clone(),
        scope: target.scope.clone(),
        depth: agent.depth.max(0) as u32,
        file_access: access,
        model: target.model.clone(),
        temperature: target.temperature,
        images: Vec::new(),
        provider: state.provider_for(&target.effective),
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx: tx.clone(),
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: Some(checkpoint.clone()),
        cancel: cancel.clone(),
        config: Some(target.effective.clone()),
        on_job_done: Some(job_hook(state.clone(), target.clone())),
        permission_asker: Some(state.permissions.clone()),
        message_id: None,
        tool_call_id: None,
    };
    stark_core::register_agent_cancel(&agent.id, cancel.clone());
    let manager = state.runs.clone();
    let done_tx = tx.clone();
    let report_state = state.clone();
    let canvas_state = state.clone();
    let canvas_chat = target.chat_id.clone();
    let worktree_path = agent.worktree_path.clone();
    let worktree_branch = agent.worktree_branch.clone();
    let worktree_base = agent.worktree_base.clone();
    tokio::spawn(async move {
        let result = run_agent(ctx, prompt).await;
        stark_core::unregister_agent_cancel(&agent.id);
        checkpoint.finalize();
        let error = result.as_ref().err().map(ToString::to_string);
        let final_state = latest.lock().ok().and_then(|guard| guard.clone());
        let status = if error.is_some() {
            "failed"
        } else if final_state
            .as_ref()
            .is_some_and(|state| state.active_node == "aborted")
        {
            "cancelled"
        } else {
            "completed"
        };
        let report = final_state
            .as_ref()
            .and_then(|state| state.outputs.get("agent_report"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = final_state
            .as_ref()
            .and_then(|state| serde_json::to_value(&state.token_usage).ok())
            .unwrap_or_else(|| json!({}));
        // Commit isolated work before the parent sees the result, then
        // persist the terminal status before `done` so the tree is accurate.
        let mut worktree_note = String::new();
        if !worktree_path.trim().is_empty() {
            let info = stark_core::worktree::WorktreeInfo {
                path: std::path::PathBuf::from(&worktree_path),
                branch: worktree_branch.clone(),
                base: worktree_base.clone(),
                repo_root: std::path::PathBuf::from(agent.repo_root.clone()),
                subdir: std::path::PathBuf::from(agent.workspace_subdir.clone()),
            };
            match stark_core::worktree::commit_changes(&info, &format!("stark {}", agent.id)) {
                Ok(outcome) => {
                    let diff = stark_core::worktree::diff(&info.path, &info.base)
                        .unwrap_or_else(|_| json!({}));
                    let _ = store
                        .set_worktree_state(&agent.id, "active", &diff, "")
                        .await;
                    if outcome["committed"].as_bool().unwrap_or(false) {
                        worktree_note = format!(
                            "\n[WORKTREE] branch={} base={}\n{}",
                            info.branch,
                            info.base,
                            outcome["stat"].as_str().unwrap_or("")
                        );
                    }
                }
                Err(commit_error) => {
                    let _ = store
                        .set_worktree_state(&agent.id, "failed", &json!({}), &commit_error)
                        .await;
                    worktree_note = format!("\n[WORKTREE ERROR] {commit_error}");
                }
            }
        }
        let full_report = match &error {
            Some(error) => format!("{report}{worktree_note}\n\n[ERROR] {error}"),
            None => format!("{report}{worktree_note}"),
        };
        // Record the terminal result and acknowledge this run's mailbox
        // messages in one transaction. A crash before this leaves the lease to
        // expire and the messages recoverable.
        let _ = store
            .finish_with_ack(&agent.id, status, &full_report, usage, &message_ids)
            .await;
        manager.finish(&canvas_chat, final_state);
        let _ = done_tx.send(ServerEvent::new(
            "done",
            json!({"status": status, "error": error}),
        ));
        // Under subagent_join a succeeded child holds its parent report until
        // non-persistent owned background work and pending inbox settle.
        if status == "completed"
            && agent.parent_id.is_some()
            && stark_config::flags::enabled("subagent_join")
        {
            while stark_core::session_join_pending(&state.store, &agent.chat_id).await {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        // Upstream `subagent` children report through a synthetic parent inbox
        // notice (`<background-result kind="subagent">`); legacy durable
        // multi-agent children keep the `[AGENT RESULT]` mailbox row.
        if agent.kind == stark_core::SUBAGENT_TOOL_KIND {
            deliver_subagent_report(&report_state, &agent, &report, error.as_deref(), status).await;
        } else {
            // The parent result is a mailbox row; notify_parent queues the
            // parent in the same transaction. A live parent is requeued by
            // its own finish_with_ack.
            let _ = store.notify_parent(&agent, &full_report, status).await;
        }
        spawn_canvas_notification(canvas_state, canvas_chat, report, status);
    });
    true
}

/// Deliver an upstream `SubagentCompletion.deliver` report for a
/// `subagent`-tool child: `<background-result kind="subagent" ...>` as a
/// steer-delivered synthetic inbox notice on the parent session, with
/// `{source:"subagent", childID, agent, state}` metadata.
async fn deliver_subagent_report(
    state: &ServerState,
    child: &AgentRecord,
    report: &str,
    error: Option<&str>,
    status: &str,
) {
    const NO_TEXT: &str = "Subagent completed without a text response.";
    let Some(parent_id) = child.parent_id.as_deref() else {
        return;
    };
    let store = match AgentStore::open(&state.harness_root).await {
        Ok(store) => store,
        Err(_) => return,
    };
    let parent = match store.get(parent_id).await {
        Ok(Some(parent)) => parent,
        _ => return,
    };
    let child = store
        .get(&child.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| child.clone());
    let child_chat_id = child.chat_id.clone();
    let parent_chat_id = parent.chat_id;
    if crate::is_stopping(&parent_chat_id) || crate::is_stopping(&child_chat_id) {
        return;
    }
    let state_word = match status {
        "completed" => "completed",
        "failed" | "error" => "error",
        "cancelled" | "interrupted" | "aborted" => "cancelled",
        other => other,
    };
    // Under subagent_join reports list nothing, ever: no still-running list
    // and no state="running" while outstanding work remains.
    let join = stark_config::flags::enabled("subagent_join");
    let outstanding = if join {
        Vec::new()
    } else {
        stark_core::session_outstanding(&state.store, &child_chat_id).await
    };
    let body = match status {
        "completed" => {
            if report.trim().is_empty() {
                NO_TEXT.to_string()
            } else {
                report.to_string()
            }
        }
        "failed" | "error" => error
            .filter(|error| !error.trim().is_empty())
            .map(str::to_string)
            .or_else(|| (!report.trim().is_empty()).then(|| report.to_string()))
            .unwrap_or_else(|| "Subagent failed".to_string()),
        "cancelled" | "interrupted" | "aborted" => {
            if !report.trim().is_empty() {
                report.to_string()
            } else if let Some(error) = error.filter(|error| !error.trim().is_empty()) {
                error.to_string()
            } else {
                "Subagent cancelled".to_string()
            }
        }
        _ => report.to_string(),
    };
    let description = child.nickname.clone();
    let agent = child.role.clone();
    let text = stark_core::render_subagent_notice(
        state_word,
        &body,
        &child_chat_id,
        &description,
        &outstanding,
        join,
    )
    .text;
    let job_id = child_chat_id.clone();
    let registry = stark_tools::job_registry::JobRegistry::for_root(state.harness_root.clone());
    if registry.get(&job_id).is_some() {
        let job_status = match state_word {
            "completed" => stark_tools::job_registry::JobStatus::Completed,
            "error" => stark_tools::job_registry::JobStatus::Error,
            "cancelled" => stark_tools::job_registry::JobStatus::Cancelled,
            _ => stark_tools::job_registry::JobStatus::Running,
        };
        registry.update(
            &job_id,
            job_status,
            (state_word == "completed").then(|| body.clone()),
            error.map(str::to_string),
        );
    }
    let Ok(Some(chat)) = state.store.get_chat(&parent_chat_id).await else {
        return;
    };
    let Ok(target) = crate::canvas_target(state, &chat) else {
        return;
    };
    let short = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let outcome = enqueue_follow_up(
        state,
        &target,
        RunInput {
            id: format!("subagent-{short}"),
            text,
            images: Vec::new(),
        },
        "synthetic",
        Delivery::Steer,
        json!({
            "description": description,
            "metadata": {
                "source": "subagent",
                "childID": child_chat_id,
                "agent": agent,
                "state": state_word,
            }
        }),
    )
    .await;
    if matches!(
        outcome,
        crate::FollowUpOutcome::Rejected | crate::FollowUpOutcome::Stopped
    ) {
        tracing::warn!(
            "subagent report for {} could not be admitted to parent {}",
            child_chat_id,
            parent_chat_id
        );
    }
}
