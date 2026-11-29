//! Schedule dispatcher.
//!
//! Owns due selection, queue marking and the follow-up admission for one
//! scheduled occurrence.

use super::*;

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
            if let Err(error) = store.mark_queued(&record.id).await {
                tracing::warn!("scheduler mark queued failed: {error}");
                continue;
            }
            let workspace = if record.workspace_path.trim().is_empty() {
                state.harness_root.clone()
            } else {
                PathBuf::from(&record.workspace_path)
            };
            let registry = agent_registry(&state);
            let mut effective = match registry.get(&record.scope).cloned() {
                Some(agent) => agent,
                None => {
                    tracing::warn!(
                        "schedule {} references missing agent '{}'; skipped",
                        record.id,
                        record.scope
                    );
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
                    if let Err(error) = store.mark_after_run(&record).await {
                        tracing::warn!("scheduler mark after run failed: {error}");
                    }
                    continue;
                }
            };
            let scope = effective.key.clone();
            let model = state
                .config
                .resolve_model(&effective.provider, &record.model)
                .map(|(_, model)| model)
                .unwrap_or_else(|_| effective.model.clone());
            effective.model = model.clone();
            let role = record
                .role
                .clone()
                .or_else(|| Some(effective.display.clone()));
            let effective = Arc::new(effective);
            let target = RunTarget {
                chat_id: record.chat_id.clone(),
                workspace_id: record.workspace_id.clone(),
                workspace,
                scope,
                role,
                model,
                temperature: record.temperature,
                depth: 0,
                agent_id: None,
                effective,
            };
            let input = RunInput {
                id: format!(
                    "schedule-{}-{}",
                    record.id,
                    record.next_run_at.replace([':', '.', '+'], "-")
                ),
                text: record.prompt.clone(),
            };
            let metadata = json!({
                "schedule_id": record.id,
                "workspace_id": record.workspace_id,
                "workspace_path": record.workspace_path,
                "agent": record.scope,
                "model": record.model,
                "temperature": record.temperature,
                "role": record.role,
            });
            let outcome =
                enqueue_follow_up(&state, &target, input, "prompt", Delivery::Queue, metadata)
                    .await;
            match outcome {
                // The inbox row is durable, so the occurrence is accepted even
                // when no run is free yet; the inbox loop starts it later.
                FollowUpOutcome::Admitted | FollowUpOutcome::Attached | FollowUpOutcome::Queued => {
                    if let Err(error) = store.mark_after_run(&record).await {
                        tracing::warn!("scheduler mark after run failed: {error}");
                    }
                }
                FollowUpOutcome::Stopped => {
                    if let Err(error) = store.release_queued(&record.id).await {
                        tracing::warn!("scheduler release queued failed: {error}");
                    }
                }
                FollowUpOutcome::Rejected => {
                    tracing::warn!("schedule {} could not be admitted", record.id);
                    if let Err(error) = store.mark_after_run(&record).await {
                        tracing::warn!("scheduler mark after run failed: {error}");
                    }
                }
            }
        }
    }
}
