//! `todowrite` — a port of upstream `tool/plugin/todo.ts` (MIT, OpenCode
//! authors). Stateless like upstream: the full list arrives on every
//! call, the reply is the `summarize` count string, and the todos ride
//! back as output + metadata. History (the rollout) is the only store;
//! there is no per-chat task file and no progress-block reinjection.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/tool/plugin/todo.ts):
//! upstream registers the tool only while the opt-in `todo` flag is on,
//! so the model cannot call it at all when off. Stark hides it from the
//! run-loop specs then (core spec shaping) but a direct call still
//! executes.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use stark_contract::PlanItem;

use crate::{ToolContext, ToolOutcome};

const STATUSES: &[&str] = &["pending", "in_progress", "completed", "cancelled"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Todo {
    content: String,
    status: String,
}

/// Upstream `summarize(todos)`, verbatim.
fn summarize(todos: &[Todo]) -> String {
    if todos.is_empty() {
        return "Todos cleared".to_string();
    }
    let count = |status: &str| todos.iter().filter(|todo| todo.status == status).count();
    let mut counts = vec![format!("{}/{} completed", count("completed"), todos.len())];
    for status in ["in_progress", "pending", "cancelled"] {
        let amount = count(status);
        if amount > 0 {
            counts.push(format!("{amount} {}", status.replace('_', " ")));
        }
    }
    let active: Vec<String> = todos
        .iter()
        .filter(|todo| todo.status == "in_progress")
        .map(|todo| serde_json::to_string(&todo.content).unwrap_or_default())
        .collect();
    let mut out = format!("Todos updated: {}", counts.join(", "));
    if !active.is_empty() {
        out.push_str(&format!(". In progress: {}", active.join(", ")));
    }
    out
}

fn parse_todos(args: &Value) -> Result<Vec<Todo>, String> {
    let Some(items) = args.get("todos").and_then(Value::as_array) else {
        return Err("todowrite requires a 'todos' array".to_string());
    };
    let mut todos = Vec::with_capacity(items.len());
    for item in items {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "todowrite todo content must be a string".to_string())?;
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| "todowrite todo status must be a string".to_string())?;
        if !STATUSES.contains(&status) {
            return Err(format!(
                "todowrite todo status must be one of: {}",
                STATUSES.join(", ")
            ));
        }
        todos.push(Todo {
            content: content.to_string(),
            status: status.to_string(),
        });
    }
    Ok(todos)
}

pub async fn todowrite(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let todos = match parse_todos(args) {
        Ok(todos) => todos,
        Err(error) => return ToolOutcome::err(format!("Error: {error}")),
    };
    if let Some(blocked) =
        crate::permissions::gate(ctx, "todowrite", &["*".to_string()], "todowrite").await
    {
        let _ = blocked;
        return ToolOutcome::err("Unable to update todos");
    }
    let output: Vec<Value> = todos
        .iter()
        .map(|todo| json!({"content": todo.content, "status": todo.status}))
        .collect();
    let plan: BTreeMap<String, Vec<PlanItem>> = BTreeMap::from([(
        ctx.scope.trim().to_lowercase(),
        todos
            .iter()
            .map(|todo| PlanItem {
                step: todo.content.clone(),
                status: todo.status.clone(),
            })
            .collect(),
    )]);
    ToolOutcome::ok(summarize(&todos))
        .with_metadata(json!({"todos": output}))
        .with_plan(plan)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn context(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir, "chat-1", Arc::new(crate::QuestionBroker::new()))
    }

    #[tokio::test]
    async fn summarize_matches_upstream_texts() {
        assert_eq!(summarize(&[]), "Todos cleared");
        let todos = vec![
            Todo {
                content: "a".into(),
                status: "completed".into(),
            },
            Todo {
                content: "b \"quoted\"".into(),
                status: "in_progress".into(),
            },
            Todo {
                content: "c".into(),
                status: "pending".into(),
            },
            Todo {
                content: "d".into(),
                status: "cancelled".into(),
            },
        ];
        assert_eq!(
            summarize(&todos),
            "Todos updated: 1/4 completed, 1 in progress, 1 pending, 1 cancelled. In progress: \"b \\\"quoted\\\"\""
        );
    }

    #[tokio::test]
    async fn todowrite_echoes_upstream_shape() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).with_scope("developer");
        let outcome = todowrite(
            &ctx,
            &json!({"todos": [
                {"content": "inspect", "status": "in_progress"},
                {"content": "ship", "status": "pending"},
            ]}),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "Todos updated: 0/2 completed, 1 in progress, 1 pending. In progress: \"inspect\""
        );
        assert_eq!(
            outcome.metadata,
            Some(json!({"todos": [
                {"content": "inspect", "status": "in_progress"},
                {"content": "ship", "status": "pending"},
            ]}))
        );

        let cleared = todowrite(&ctx, &json!({"todos": []})).await;
        assert_eq!(cleared.content, "Todos cleared");

        let bad_status = todowrite(
            &ctx,
            &json!({"todos": [{"content": "x", "status": "doing"}]}),
        )
        .await;
        assert!(bad_status.is_error);
        assert!(
            bad_status.content.contains("status must be one of"),
            "{}",
            bad_status.content
        );

        let missing = todowrite(&ctx, &json!({})).await;
        assert!(missing.is_error);
    }
}
