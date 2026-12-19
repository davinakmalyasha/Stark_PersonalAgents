//! `request_secret` tool + env-secret instruction plumbing — ports of
//! upstream `packages/core/src/tool/plugin/env-secret.ts` and
//! `packages/core/src/env-secret/instructions.ts` (MIT, OpenCode
//! authors), on the stark-store secret table.
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/tool/plugin/env-secret.ts):
//! - There is no desktop Secrets settings UI yet, so the upstream
//!   fallback text ("Settings › Secrets, or /secret <name>") is adapted
//!   to the write-only REST API (`PUT /api/experimental/secret`); the
//!   tool still re-reads the store after "Done", like upstream.
//! - Without an attached canonical permission asker, the broker form
//!   itself is the consent point (upstream deployments always attach
//!   the permission service).

use serde_json::{Value, json};

use stark_tools::ToolOutcome;

use crate::RunContext;

/// Upstream tool description, verbatim (tool/plugin/env-secret.ts).
pub const REQUEST_SECRET_DESCRIPTION: &str = "Request a named environment secret (such as an API key) from the user via a masked, write-only UI prompt.\nUse this tool when a command or task requires an environment variable secret (e.g. ELEVENLABS_API_KEY) that is not currently configured.\nThe user enters the secret directly into OpenCode's local secret store; this tool returns only confirmation that it is set and injected into shell commands (outputs are best-effort scrubbed).";

/// Dynamic tool spec (upstream registers the tool only while the
/// `env_secrets` flag is on; Stark pushes it into the run-loop specs
/// under the same gate instead of freezing it into the contract).
pub fn request_secret_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "request_secret",
            "description": REQUEST_SECRET_DESCRIPTION,
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Environment variable name to request (uppercase POSIX identifier, e.g. ELEVENLABS_API_KEY)"
                    },
                    "reason": {
                        "type": "string",
                        "description": "Short explanation shown to the user describing why this secret is needed"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["project", "global"],
                        "description": "Suggested scope for storing the secret: project (default) or global"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }
    })
}

/// Pushes the `request_secret` spec into a run's tool specs when the
/// `env_secrets` flag is on (upstream registers the tool only then).
pub fn push_request_secret_spec(specs: &mut Vec<Value>) {
    if !stark_config::flags::enabled("env_secrets") {
        return;
    }
    if !specs
        .iter()
        .any(|spec| spec["function"]["name"] == "request_secret")
    {
        specs.push(request_secret_spec());
    }
}

fn fallback_message(name: &str, reason: Option<&str>) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(reason) = reason.filter(|reason| !reason.trim().is_empty()) {
        lines.push(reason.to_string());
    }
    lines.push(format!(
        "Add {name} through the secret API (PUT /api/experimental/secret) — never paste the value here — then choose Done."
    ));
    lines.join("\n\n")
}

fn selected_option(answers: &[Value], id: &str) -> Option<String> {
    let answer = answers
        .iter()
        .find(|answer| answer.get("id").and_then(Value::as_str) == Some(id))?;
    let selected = answer.get("selected")?.as_array()?;
    selected.iter().find_map(|item| match item {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => object
            .get("text")
            .or_else(|| object.get("label"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    })
}

async fn effective_scope(
    store: &stark_store::ChatStore,
    project_id: &str,
    name: &str,
) -> Option<String> {
    let rows = store.env_secret_list(Some(project_id), None).await.ok()?;
    rows.iter()
        .find(|row| row.name == name && row.scope == "project")
        .map(|_| "project".to_string())
        .or_else(|| {
            rows.iter()
                .find(|row| row.name == name && row.scope == "global")
                .map(|_| "global".to_string())
        })
}

/// Upstream `permission.assert({action: "request_secret", resources:
/// [name], save: ["*"], ...invocation})`, mapped to the tool's
/// `Permission denied: <name>` failure. Only runs when the canonical
/// asker is attached; legacy asker-less contexts keep the form as the
/// consent point.
async fn assert_request_secret_permission(ctx: &RunContext, name: &str) -> Option<ToolOutcome> {
    let asker = ctx.permission_asker.as_ref()?;
    let input = stark_tools::PermissionAskInput {
        id: None,
        session_id: ctx.chat_id.clone(),
        agent: Some(ctx.scope.clone()),
        action: "request_secret".to_string(),
        resources: vec![name.to_string()],
        save: Some(vec!["*".to_string()]),
        metadata: None,
        source: match (&ctx.message_id, &ctx.tool_call_id) {
            (Some(message_id), Some(tool_call_id)) => Some(json!({
                "type": "tool",
                "messageID": message_id,
                "id": tool_call_id,
            })),
            _ => None,
        },
        unattended: None,
    };
    let result = if stark_policy::auto_approve(ctx.store.harness_root()) {
        asker
            .assert_not_denied(input)
            .await
            .map_err(|error| match error {
                stark_tools::PermissionAskError::Corrected(feedback) => feedback,
                _ => format!("Permission denied: {name}"),
            })
    } else {
        asker
            .assert_permission(input, ctx.cancel.clone())
            .await
            .map_err(|error| match error {
                stark_tools::PermissionAskError::Corrected(feedback) => feedback,
                stark_tools::PermissionAskError::AlreadyExists(id) => {
                    format!("Permission request already pending: {id}")
                }
                stark_tools::PermissionAskError::Cancelled => {
                    "Permission request cancelled because the location shut down.".to_string()
                }
                _ => format!("Permission denied: {name}"),
            })
    };
    match result {
        Ok(()) => None,
        Err(message) => Some(ToolOutcome::err(message)),
    }
}

/// The `request_secret` tool (upstream `EnvSecretTool` execute).
pub async fn request_secret(ctx: &RunContext, args: &Value) -> ToolOutcome {
    // Upstream registers the tool only under the flag; a direct call
    // with the flag off refuses (the spec push is flag-gated too).
    if !stark_config::flags::enabled("env_secrets") {
        return ToolOutcome::err(
            "request_secret is not available: enable experimental.env_secrets",
        );
    }
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return ToolOutcome::err("request_secret requires name");
    }
    if let Err(error) = stark_store::env_secrets::validate_name(name) {
        return ToolOutcome::err(error.to_string());
    }
    if stark_store::env_secrets::RESERVED_NAMES.contains(&name) {
        return ToolOutcome::err(format!("Environment variable name is reserved: {name}"));
    }
    let reason = args.get("reason").and_then(Value::as_str);
    let default_scope = match args.get("scope").and_then(Value::as_str) {
        Some("global") => "global",
        Some("project") | None => "project",
        Some(other) => {
            return ToolOutcome::err(format!(
                "Invalid scope '{other}': expected project or global"
            ));
        }
    };
    if let Some(outcome) = assert_request_secret_permission(ctx, name).await {
        return outcome;
    }
    let Ok(store) = stark_store::env_secrets::cached_store(ctx.store.harness_root()).await else {
        return ToolOutcome::err("secret store unavailable");
    };
    let project_id = ctx.workspace_id.as_str();
    if let Some(scope) = effective_scope(&store, project_id, name).await {
        return ToolOutcome::ok(format!(
            "{name} is already set ({scope} scope) and available in shell commands."
        ))
        .with_metadata(json!({"name": name, "scope": scope, "status": "already_set"}));
    }

    let questions = vec![
        json!({
            "id": "status",
            "question": fallback_message(name, reason),
            "options": ["Done, it is added", "Not now"],
        }),
        json!({
            "id": "scope",
            "question": format!("Scope for {name}"),
            "options": ["Project", "Global"],
        }),
    ];
    let answers = match ctx.questions.ask(&ctx.chat_id, questions, 180).await {
        Ok(answers) => answers,
        Err(_) => {
            return ToolOutcome::err(format!(
                "The secret request for {name} was cancelled before a value was provided."
            ))
            .with_metadata(json!({"name": name, "cancelled": true}));
        }
    };
    match selected_option(&answers, "status").as_deref() {
        Some(status) if status.starts_with("Done") => {}
        _ => {
            return ToolOutcome::err(format!("The user chose not to provide {name} now."))
                .with_metadata(json!({"name": name, "skipped": true}));
        }
    }
    let _ = default_scope; // Advisory only: the stored scope wins on re-read.
    // Re-read the store to verify the secret was actually persisted
    // via the write-only API (upstream behavior).
    match effective_scope(&store, project_id, name).await {
        Some(scope) => ToolOutcome::ok(format!(
            "{name} is now set ({scope} scope) and available in shell commands."
        ))
        .with_metadata(json!({"name": name, "scope": scope, "status": "set"})),
        None => ToolOutcome::err(format!(
            "{name} is still not set. The user has to add it through PUT /api/experimental/secret before shell commands can use it."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn selected_option_reads_status_answer() {
        let answers = vec![
            json!({"id": "status", "selected": ["Done, it is added"]}),
            json!({"id": "scope", "selected": ["Global"]}),
        ];
        assert_eq!(
            selected_option(&answers, "status").as_deref(),
            Some("Done, it is added")
        );
        assert_eq!(
            selected_option(&answers, "scope").as_deref(),
            Some("Global")
        );
        assert_eq!(selected_option(&answers, "missing"), None);
    }

    #[test]
    fn fallback_message_includes_reason() {
        let text = fallback_message("API_KEY", Some("needed for calls"));
        assert!(text.starts_with("needed for calls\n\nAdd API_KEY"));
        assert!(text.contains("PUT /api/experimental/secret"));
    }

    #[tokio::test]
    async fn request_secret_reports_already_set_and_invalid_names() {
        // SAFETY: same-process test flag flip; resolution re-reads env.
        unsafe { std::env::set_var("OPENCODE_FLAGS", "env_secrets") };
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        store
            .env_secret_set("API_KEY", "s3cr3t-value", "project", Some("ws-1"))
            .await
            .unwrap();
        let ctx = test_context(store, dir.path());
        let already = request_secret(&ctx, &json!({"name": "API_KEY"})).await;
        assert!(!already.is_error, "{}", already.content);
        assert!(already.content.contains("already set (project scope)"));
        assert_eq!(
            already.metadata.as_ref().unwrap()["status"],
            json!("already_set")
        );
        let invalid = request_secret(&ctx, &json!({"name": "lower"})).await;
        assert!(invalid.is_error);
        let reserved = request_secret(&ctx, &json!({"name": "PATH"})).await;
        assert!(reserved.is_error);
        assert!(reserved.content.contains("reserved"));
    }

    struct RecordingAsker {
        inputs: Arc<std::sync::Mutex<Vec<stark_tools::PermissionAskInput>>>,
        allow: bool,
    }

    impl stark_tools::PermissionAsker for RecordingAsker {
        fn assert_permission<'a>(
            &'a self,
            input: stark_tools::PermissionAskInput,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            self.inputs.lock().unwrap().push(input);
            let allow = self.allow;
            Box::pin(async move {
                if allow {
                    Ok(())
                } else {
                    Err(stark_tools::PermissionAskError::Declined)
                }
            })
        }

        fn assert_not_denied<'a>(
            &'a self,
            input: stark_tools::PermissionAskInput,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            self.inputs.lock().unwrap().push(input);
            let allow = self.allow;
            Box::pin(async move {
                if allow {
                    Ok(())
                } else {
                    Err(stark_tools::PermissionAskError::Declined)
                }
            })
        }

        fn is_action_denied<'a>(
            &'a self,
            _session_id: &'a str,
            _agent: Option<String>,
            _action: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<bool, stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test]
    async fn request_secret_asserts_permission_with_tool_source() {
        // SAFETY: same-process test flag flip; resolution re-reads env.
        unsafe { std::env::set_var("OPENCODE_FLAGS", "env_secrets") };
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        store
            .env_secret_set("API_KEY", "s3cr3t-value", "project", Some("ws-1"))
            .await
            .unwrap();

        // Denied: permission runs before the already-set fast path.
        let inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut ctx = test_context(store.clone(), dir.path());
        ctx.permission_asker = Some(Arc::new(RecordingAsker {
            inputs: inputs.clone(),
            allow: false,
        }));
        ctx.message_id = Some("msg_1".to_string());
        ctx.tool_call_id = Some("call_1".to_string());
        let denied = request_secret(&ctx, &json!({"name": "API_KEY"})).await;
        assert!(denied.is_error);
        assert_eq!(denied.content, "Permission denied: API_KEY");
        {
            let seen = inputs.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].action, "request_secret");
            assert_eq!(seen[0].resources, vec!["API_KEY".to_string()]);
            assert_eq!(seen[0].save, Some(vec!["*".to_string()]));
            assert_eq!(
                seen[0].source,
                Some(json!({
                    "type": "tool",
                    "messageID": "msg_1",
                    "id": "call_1",
                }))
            );
        }

        // Allowed: the already-set result still follows the assert.
        ctx.permission_asker = Some(Arc::new(RecordingAsker {
            inputs: inputs.clone(),
            allow: true,
        }));
        let already = request_secret(&ctx, &json!({"name": "API_KEY"})).await;
        assert!(!already.is_error, "{}", already.content);
        assert!(already.content.contains("already set (project scope)"));
        assert_eq!(inputs.lock().unwrap().len(), 2);
    }

    fn test_context(store: stark_store::ChatStore, root: &std::path::Path) -> RunContext {
        let (tx, _) = tokio::sync::broadcast::channel(4);
        let provider = stark_providers::Provider::new(stark_providers::ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        RunContext {
            group: None,
            chat_id: "chat-1".to_string(),
            workspace_id: "ws-1".to_string(),
            workspace: root.to_path_buf(),
            role: None,
            scope: "agent".to_string(),
            depth: 0,
            file_access: crate::FileAccess::Write,
            model: "mock".to_string(),
            temperature: 0.0,
            images: Vec::new(),
            provider,
            store,
            questions: Arc::new(stark_tools::QuestionBroker::new()),
            tx,
            latest: Arc::new(std::sync::Mutex::new(None)),
            steering: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            follow_up: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            checkpoint: None,
            cancel: tokio_util::sync::CancellationToken::new(),
            config: None,
            on_job_done: None,
            permission_asker: None,
            message_id: None,
            tool_call_id: None,
        }
    }
}
