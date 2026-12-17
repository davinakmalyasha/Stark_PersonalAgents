//! Tool-side permission gate backed by `.deep_agents/permissions.json`.
//!
//! Stark permission gate: `deny` blocks before execution, `ask` prompts the
//! user (subagents are non-interactive and are blocked), `allow` passes through.
//! `STARK_AUTO_APPROVE` (or `"auto_approve": true`) turns asks into allows,
//! but never overrides a deny.

use serde_json::{Value, json};

use stark_policy::{Effect, PermissionSet};

use crate::{ToolContext, ToolOutcome};

pub async fn effect(ctx: &ToolContext, action: &str, resources: &[String]) -> Effect {
    PermissionSet::load_for(&ctx.harness_root, &ctx.scope).evaluate(action, resources)
}

/// Canonical permission-service surface (upstream
/// `Permission.Service`): the gate delegates evaluation here when an
/// asker is attached; the implementation lives in stark-core.
#[derive(Clone)]
pub struct PermissionAskInput {
    pub id: Option<String>,
    pub session_id: String,
    pub agent: Option<String>,
    pub action: String,
    pub resources: Vec<String>,
    pub save: Option<Vec<String>>,
    pub metadata: Option<Value>,
    pub source: Option<Value>,
    pub unattended: Option<Vec<stark_policy::PermissionRule>>,
}

pub struct PermissionAskResult {
    pub id: String,
    pub effect: String,
}

#[derive(Clone, Debug)]
pub enum PermissionAskError {
    Blocked {
        message: String,
        rules: Vec<stark_policy::PermissionRule>,
        permission: String,
        resources: Vec<String>,
    },
    Declined,
    /// The location shut down while the request was pending (upstream
    /// `Permission.CancelledError`).
    Cancelled,
    Corrected(String),
    NotFound,
    SessionNotFound,
    AlreadyExists(String),
    Internal(String),
}

pub trait PermissionAsker: Send + Sync {
    fn assert_permission<'a>(
        &'a self,
        input: PermissionAskInput,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
    >;
    fn assert_not_denied<'a>(
        &'a self,
        input: PermissionAskInput,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
    >;
    /// Whether every resource for `action` is guaranteed denied
    /// (upstream `isActionDenied`); used to hide the subagent tool.
    fn is_action_denied<'a>(
        &'a self,
        session_id: &'a str,
        agent: Option<String>,
        action: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<bool, PermissionAskError>> + Send + 'a>,
    >;
}

/// Doom-loop gate: `Some(outcome)` blocks the repeat, `None` lets it run.
pub async fn doom_loop_gate(ctx: &ToolContext, tool: &str) -> Option<ToolOutcome> {
    gate(ctx, "doom_loop", &[tool.to_string()], tool).await
}

/// Absolute path arguments that point outside the workspace (used by the
/// `external_directory` rule for shell commands).
pub fn external_paths(command: &str, workspace: &std::path::Path) -> Vec<String> {
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let Some(tokens) = shlex::split(command) else {
        return Vec::new();
    };
    let mut outside = Vec::new();
    for token in tokens {
        let candidate = token.trim_matches(|character| character == '"' || character == '\'');
        let looks_absolute = candidate.starts_with('/')
            || candidate.starts_with('\\')
            || candidate.chars().nth(1) == Some(':');
        if !looks_absolute || candidate.len() < 3 {
            continue;
        }
        let path = std::path::Path::new(candidate);
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !resolved.starts_with(&root) {
            outside.push(resolved.to_string_lossy().to_string());
        }
    }
    outside
}

fn session_key(action: &str, resources: &[String]) -> String {
    format!("{action}\u{0}{}", resources.join("\u{1}"))
}

/// Upstream `Permission.site(url)` — what "Allow always" saves for a web URL:
/// its site (origin with and without a path), or the exact URL when it has no
/// parseable origin; URLs with wildcard characters save nothing.
pub fn webfetch_site(url: &str) -> Vec<String> {
    let has_prefix = |prefix: &str| {
        url.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    let scheme_len = if has_prefix("https://") {
        Some(8)
    } else if has_prefix("http://") {
        Some(7)
    } else {
        None
    };
    if let Some(scheme_len) = scheme_len {
        let authority = &url[scheme_len..];
        let mut end = authority.len();
        let mut delimiter = None;
        for (index, character) in authority.char_indices() {
            if matches!(character, '/' | '\\' | '?' | '#' | '@' | '*') || character.is_whitespace()
            {
                end = index;
                delimiter = Some(character);
                break;
            }
        }
        let delimiter_ok =
            delimiter.is_none_or(|character| matches!(character, '/' | '\\' | '?' | '#'));
        if end > 0 && delimiter_ok {
            let origin = &url[..scheme_len + end];
            return vec![origin.to_string(), format!("{origin}/*")];
        }
    }
    if url.contains('*') || url.contains('?') {
        Vec::new()
    } else {
        vec![url.to_string()]
    }
}

fn permission_input(
    ctx: &ToolContext,
    action: &str,
    resources: &[String],
    metadata: Option<Value>,
    save: Option<Vec<String>>,
) -> PermissionAskInput {
    PermissionAskInput {
        id: None,
        session_id: ctx.chat_id.clone(),
        agent: Some(ctx.scope.clone()),
        action: action.to_string(),
        resources: resources.to_vec(),
        save,
        metadata,
        source: match (&ctx.message_id, &ctx.tool_call_id) {
            (Some(message_id), Some(tool_call_id)) => Some(json!({
                "type": "tool",
                "messageID": message_id,
                "id": tool_call_id,
            })),
            _ => None,
        },
        unattended: None,
    }
}

/// Returns `Some(blocked_outcome)` when the call must not run.
pub async fn gate(
    ctx: &ToolContext,
    action: &str,
    resources: &[String],
    label: &str,
) -> Option<ToolOutcome> {
    gate_with_metadata(ctx, action, resources, label, None).await
}

/// Like [`gate`], carrying request metadata (upstream `Permission.assert`).
pub async fn gate_with_metadata(
    ctx: &ToolContext,
    action: &str,
    resources: &[String],
    label: &str,
    metadata: Option<Value>,
) -> Option<ToolOutcome> {
    let key = session_key(action, resources);
    if ctx.approvals.is_session_allowed(&key) {
        return None;
    }
    // Canonical service path: evaluation (agent + session + saved
    // rules) and ask/reply live in PermissionService. The sandbox
    // never-approve profile keeps its legacy file-rule behavior.
    let sandbox_never = stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
        == stark_sandbox::ApprovalPolicy::Never;
    if let Some(asker) = &ctx.permission_asker
        && !sandbox_never
    {
        // Upstream save patterns: path actions save their resources;
        // glob/grep save the universal pattern; webfetch saves the site.
        let save = match action {
            "read" | "edit" | "external_directory" => Some(resources.to_vec()),
            "glob" | "grep" => Some(vec!["*".to_string()]),
            "webfetch" => Some(
                resources
                    .iter()
                    .flat_map(|resource| webfetch_site(resource))
                    .collect(),
            ),
            _ => None,
        };
        let input = permission_input(ctx, action, resources, metadata, save);
        if stark_policy::auto_approve(&ctx.harness_root) {
            return match asker.assert_not_denied(input).await {
                Ok(()) => None,
                Err(PermissionAskError::Blocked { message, .. }) => {
                    Some(ToolOutcome::err(format!("[BLOCKED] {message}")))
                }
                Err(_) => Some(ToolOutcome::err(format!(
                    "[BLOCKED] {action} on {label} was not approved."
                ))),
            };
        }
        return match asker.assert_permission(input, ctx.cancel.clone()).await {
            Ok(()) => None,
            Err(PermissionAskError::Blocked { message, .. }) => {
                Some(ToolOutcome::err(format!("[BLOCKED] {message}")))
            }
            Err(PermissionAskError::Declined | PermissionAskError::NotFound) => Some(
                ToolOutcome::err(format!("[BLOCKED] {action} on {label} was not approved.")),
            ),
            Err(PermissionAskError::Cancelled) => Some(ToolOutcome::err_class(
                crate::ToolErrorClass::Cancelled,
                "Permission request cancelled because the location shut down.",
            )),
            Err(PermissionAskError::Corrected(feedback)) => Some(ToolOutcome::err(feedback)),
            Err(PermissionAskError::SessionNotFound | PermissionAskError::Internal(_)) => Some(
                ToolOutcome::err(format!("[BLOCKED] {action} on {label} was not approved.")),
            ),
            Err(PermissionAskError::AlreadyExists(id)) => Some(ToolOutcome::err(format!(
                "[BLOCKED] Permission request already pending: {id}"
            ))),
        };
    }
    match effect(ctx, action, resources).await {
        Effect::Allow => None,
        Effect::Deny => Some(ToolOutcome::err(format!(
            "[BLOCKED] {action} denied by permissions.json ({label}). Change the request or update the rule."
        ))),
        Effect::Ask => {
            if stark_policy::auto_approve(&ctx.harness_root) {
                return None;
            }
            if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
                == stark_sandbox::ApprovalPolicy::Never
            {
                return Some(ToolOutcome::err(format!(
                    "[BLOCKED] {action} on {label} requires approval, but approval policy is 'never'. Change the request or update STARK_APPROVAL."
                )));
            }
            if ctx.depth > 0 {
                return Some(ToolOutcome::err(format!(
                    "[BLOCKED] Subagents run non-interactively; {action} on {label} requires user approval."
                )));
            }
            match ask_user(ctx, action, label).await {
                AskOutcome::Once => None,
                AskOutcome::Session => {
                    ctx.approvals.allow_session(&key);
                    None
                }
                AskOutcome::Deny => Some(ToolOutcome::err(format!(
                    "[BLOCKED] {action} on {label} was not approved."
                ))),
            }
        }
    }
}

/// Upstream `Permission.assertNotDenied`: redirect hops are denied when the
/// rules already deny them, but never trigger an approval prompt.
pub async fn assert_not_denied(
    ctx: &ToolContext,
    action: &str,
    resources: &[String],
    label: &str,
    metadata: Option<Value>,
) -> Option<ToolOutcome> {
    let sandbox_never = stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
        == stark_sandbox::ApprovalPolicy::Never;
    if let Some(asker) = &ctx.permission_asker
        && !sandbox_never
    {
        let input = permission_input(ctx, action, resources, metadata, None);
        return match asker.assert_not_denied(input).await {
            Ok(()) => None,
            Err(PermissionAskError::Blocked { message, .. }) => {
                Some(ToolOutcome::err(format!("[BLOCKED] {message}")))
            }
            Err(PermissionAskError::Cancelled) => Some(ToolOutcome::err_class(
                crate::ToolErrorClass::Cancelled,
                "Permission request cancelled because the location shut down.",
            )),
            Err(PermissionAskError::Corrected(feedback)) => Some(ToolOutcome::err(feedback)),
            Err(_) => Some(ToolOutcome::err(format!(
                "[BLOCKED] {action} on {label} was not approved."
            ))),
        };
    }
    match effect(ctx, action, resources).await {
        Effect::Deny => Some(ToolOutcome::err(format!(
            "[BLOCKED] {action} denied by permissions.json ({label}). Change the request or update the rule."
        ))),
        Effect::Allow | Effect::Ask => None,
    }
}

enum AskOutcome {
    Once,
    Session,
    Deny,
}

async fn ask_user(ctx: &ToolContext, action: &str, label: &str) -> AskOutcome {
    let question = json!({
        "id": format!("permission-{action}"),
        "header": "Permission",
        "question": format!("Allow this {action}?\n\n{label}"),
        "options": ["Allow once", "Allow for session", "Deny"],
    });
    let Ok(answers) = ctx.questions.ask(&ctx.chat_id, vec![question], 300).await else {
        return AskOutcome::Deny;
    };
    let selected = answers.iter().find_map(|answer| {
        answer
            .get("selected")
            .and_then(serde_json::Value::as_array)
            .and_then(|selected| selected.first())
            .and_then(serde_json::Value::as_str)
    });
    match selected {
        Some("Allow once") => AskOutcome::Once,
        Some("Allow for session") => AskOutcome::Session,
        _ => AskOutcome::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct RecordingAsker {
        sources: Arc<std::sync::Mutex<Vec<Option<Value>>>>,
    }

    impl PermissionAsker for RecordingAsker {
        fn assert_permission<'a>(
            &'a self,
            input: PermissionAskInput,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
        > {
            self.sources.lock().unwrap().push(input.source);
            Box::pin(async { Ok(()) })
        }

        fn assert_not_denied<'a>(
            &'a self,
            input: PermissionAskInput,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
        > {
            self.sources.lock().unwrap().push(input.source);
            Box::pin(async { Ok(()) })
        }

        fn is_action_denied<'a>(
            &'a self,
            _session_id: &'a str,
            _agent: Option<String>,
            _action: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, PermissionAskError>> + Send + 'a>,
        > {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test]
    async fn permission_gate_stamps_tool_call_source() {
        let dir = tempfile::tempdir().unwrap();
        let sources = Arc::new(std::sync::Mutex::new(Vec::new()));
        let asker = Arc::new(RecordingAsker {
            sources: sources.clone(),
        });
        let ctx = crate::ToolContext::new(
            dir.path(),
            "chat-source",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_harness_root(dir.path())
        .with_permission_asker(Some(asker))
        .with_call_source("msg_assistant_1", "call_tool_1");
        let blocked = gate(
            &ctx,
            "read",
            &["/tmp/outside.txt".to_string()],
            "read /tmp/outside.txt",
        )
        .await;
        assert!(blocked.is_none());
        let seen = sources.lock().unwrap();
        assert_eq!(
            seen.as_slice(),
            &[Some(json!({
                "type": "tool",
                "messageID": "msg_assistant_1",
                "id": "call_tool_1",
            }))]
        );
    }
}
