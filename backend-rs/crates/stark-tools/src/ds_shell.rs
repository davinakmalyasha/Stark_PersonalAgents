//! Shell tool, ported from
//! `vendor/opencode/packages/core/src/tool/plugin/shell.ts` (+
//! `shell/result.ts` semantics).
//!
//! The execution contract mirrors upstream byte-for-byte where observable:
//! `shell` input `{command, workdir?, timeout?, background?}`, foreground
//! timeout moves to background (never kills), explicit background timeout
//! stops, completion notifications via `<background-result kind="shell">`,
//! structured metadata mirror, and the verbatim do-not-poll instruction.
//! Stark-only layers stay in front of `create` (policy, approvals,
//! sandbox) — upstream's `prepare` hook point.
//! DIVERGES FROM vendor/opencode (packages/core/src/tool/plugin/shell.ts):
//! Stark's permission engine decides approvals; legacy `bash` arguments
//! (`timeoutMs`, `run_in_background`, `description`) are still accepted.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use stark_store::ShellRecord;

use crate::paths::resolve_workspace_path;
use crate::shell::{CreateShellInput, ShellError, ShellManager};
use crate::{ToolContext, ToolErrorClass, ToolOutcome};

pub const DEFAULT_TIMEOUT_MS: i64 = 120_000;

pub const BACKGROUND_INSTRUCTION: &str = "You will be notified automatically when the command finishes. The notification will include the command's output. Unless the user explicitly asks otherwise, DO NOT poll for completion, even if you need the final result to continue. Repeatedly sleeping and reading or searching the output file is polling, not useful work. You may read the current output if it lets you do useful work now, but do not repeatedly check it while waiting for the command to finish. Keep working on anything that does not depend on the result. If you have nothing else to do, end your response; you will be resumed automatically when the command finishes.";

/// Upstream `ShellPersistent.wording.marker`.
pub const PERSISTENT_MARKER_WORDING: &str = "Set persistent: true only when someone will use the process after you finish your task; a process started only to help you complete the task is not persistent.";
/// Upstream `ShellPersistent.wording.cleanup`.
pub const PERSISTENT_CLEANUP_WORDING: &str = "Before your final message, stop any background process you started that nobody needs after you finish.";

/// Upstream `backgroundInstruction(wait)`: what a backgrounded
/// command's result tells the model once `wait` can block on it.
pub fn background_instruction(wait: bool) -> &'static str {
    if wait {
        "You will be notified when the command finishes, with its output. Keep working on anything that doesn't depend on it, and call `wait` when you have nothing else to do. Don't poll, sleep, or re-read its output while waiting."
    } else {
        BACKGROUND_INSTRUCTION
    }
}

/// Upstream tool description (dynamic per selected shell + OS).
pub fn shell_description(code_mode: bool) -> String {
    let shell = crate::shell_select::resolve(crate::shell_select::ShellPriority::Compat);
    let shell_name = crate::shell_select::name(&shell);
    let os = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        std::env::consts::OS
    };
    let mut parts = vec![
        "Execute a shell command and return its output.".to_string(),
        format!("Commands run on {os} using {shell_name}."),
        "Quote file paths containing spaces or special characters.".to_string(),
        "Prefer dedicated tools over shell commands when possible.".to_string(),
        "When output is large, the full result is saved to a file and a truncated preview is returned.".to_string(),
        "Rely on automatic truncation unless filtering the output is more useful.".to_string(),
    ];
    if code_mode {
        parts.push(
            if stark_config::flags::enabled("codemode_shell_timeout") {
                "A command still running after its timeout is stopped and the call throws."
            } else {
                "Commands run until they exit."
            }
            .to_string(),
        );
    } else {
        parts
            .push("Commands still running after their timeout move to the background.".to_string());
        parts.push(
            "Background commands return immediately, and you will be notified when they complete."
                .to_string(),
        );
    }
    if crate::subagent_join_enabled() {
        parts.push(PERSISTENT_CLEANUP_WORDING.to_string());
    }
    parts.push(
        "The current session ID is available in the OPENCODE_SESSION_ID environment variable."
            .to_string(),
    );
    parts.join(" ")
}

fn resolve_workdir(
    ctx: &ToolContext,
    raw: Option<&str>,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => {
            let candidate = PathBuf::from(raw);
            let joined = if candidate.is_absolute() {
                candidate
            } else {
                ctx.current_dir().join(candidate)
            };
            if allow_outside {
                return Ok(joined.canonicalize().unwrap_or(joined));
            }
            resolve_workspace_path(&ctx.workspace, &joined.to_string_lossy())
        }
        None => Ok(ctx.current_dir()),
    }
}

async fn approve_command(ctx: &ToolContext, command: &str, reason: &str) -> bool {
    let question = json!({
        "id": "bash-approval",
        "question": format!("Allow this command?\n\n{command}"),
        "header": "Approval",
        "detail": reason,
        "options": ["Approve", "Allow for session", "Always allow", "Deny"],
    });
    let Ok(answers) = ctx.questions.ask(&ctx.chat_id, vec![question], 300).await else {
        return false;
    };
    let selected = answers.iter().find_map(|answer| {
        answer
            .get("selected")
            .and_then(Value::as_array)
            .and_then(|selected| selected.first())
            .and_then(Value::as_str)
    });
    match selected {
        Some("Approve") => true,
        Some("Allow for session") => {
            if let Some(tokens) = shlex::split(command) {
                ctx.approvals.approve(&tokens);
            }
            true
        }
        Some("Always allow") => {
            if let Some(tokens) = shlex::split(command) {
                ctx.approvals.approve(&tokens);
                if let Err(error) = stark_policy::append_allow_prefix(&tokens) {
                    tracing::warn!("could not persist approved command prefix: {error}");
                }
            }
            true
        }
        _ => false,
    }
}

/// Permission/policy preparation shared with the core machine-shell
/// branch (stark-core executes machine commands; the policy gate
/// stays here next to the local spawn path).
#[allow(clippy::result_large_err)]
pub async fn prepare_shell(ctx: &ToolContext, command: &str) -> Result<PathBuf, ToolOutcome> {
    prepare(ctx, command).await
}

#[allow(clippy::result_large_err)]
async fn prepare(ctx: &ToolContext, command: &str) -> Result<PathBuf, ToolOutcome> {
    let policy = stark_policy::evaluate_command(command);
    let permission = crate::permissions::effect(ctx, "bash", &[command.to_string()]).await;
    if matches!(permission, stark_policy::Effect::Deny) {
        return Err(ToolOutcome::err(format!(
            "[BLOCKED] Command denied by permissions.json: {command}"
        )));
    }
    if matches!(policy.decision, stark_policy::Decision::Forbidden) {
        return Err(ToolOutcome::err(format!(
            "[BLOCKED] Command denied by policy: {}",
            policy.reason.unwrap_or_else(|| "forbidden".to_string())
        )));
    }
    let auto = stark_policy::auto_approve(&ctx.harness_root);
    let read_only_command = stark_policy::check_read_only(command).is_ok();
    let outside = crate::permissions::external_paths(command, &ctx.workspace);
    if !outside.is_empty() && !auto && !read_only_command {
        match crate::permissions::effect(ctx, "external_directory", &outside).await {
            stark_policy::Effect::Deny => {
                return Err(ToolOutcome::err(format!(
                    "[BLOCKED] external_directory denied: {}",
                    outside.join(", ")
                )));
            }
            stark_policy::Effect::Ask => {
                if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
                    == stark_sandbox::ApprovalPolicy::Never
                {
                    return Err(ToolOutcome::err(format!(
                        "[BLOCKED] external_directory requires approval, but approval policy is 'never': {}",
                        outside.join(", ")
                    )));
                }
                if ctx.depth > 0
                    || !approve_command(
                        ctx,
                        command,
                        "This command touches paths outside the workspace.",
                    )
                    .await
                {
                    return Err(ToolOutcome::err(format!(
                        "[BLOCKED] external_directory requires approval: {}",
                        outside.join(", ")
                    )));
                }
            }
            stark_policy::Effect::Allow => {}
        }
    }
    if (matches!(policy.decision, stark_policy::Decision::Prompt)
        || matches!(permission, stark_policy::Effect::Ask))
        && !ctx.approvals.is_approved(command)
        && !auto
    {
        if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
            == stark_sandbox::ApprovalPolicy::Never
        {
            return Err(ToolOutcome::err(format!(
                "[BLOCKED] Command requires approval, but approval policy is 'never': {}",
                policy.reason.unwrap_or_else(|| "prompt".to_string())
            )));
        }
        if ctx.depth > 0 {
            return Err(ToolOutcome::err(format!(
                "[BLOCKED] Subagents run non-interactively; command requires approval: {}",
                policy.reason.unwrap_or_else(|| "prompt".to_string())
            )));
        }
        if !approve_command(
            ctx,
            command,
            policy
                .reason
                .as_deref()
                .unwrap_or("This command requires approval."),
        )
        .await
        {
            return Err(ToolOutcome::err(format!(
                "[BLOCKED] Command requires approval: {}",
                policy.reason.unwrap_or_else(|| "prompt".to_string())
            )));
        }
    }
    let workdir = resolve_workdir(ctx, None, read_only_command)
        .map_err(|error| ToolOutcome::err(format!("Error: {error}")))?;
    Ok(workdir)
}

fn tool_env(ctx: &ToolContext) -> Vec<(String, String)> {
    let mut env = vec![
        ("AGENT".to_string(), "1".to_string()),
        ("OPENCODE".to_string(), "1".to_string()),
        (
            "AI_AGENT".to_string(),
            std::env::var("AI_AGENT")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "opencode".to_string()),
        ),
        ("OPENCODE_SESSION_ID".to_string(), ctx.chat_id.clone()),
    ];
    // Append a bundled ripgrep dir when rg is not already on PATH
    // (upstream appends the installed rg so search tools keep working).
    if crate::shell_select::find_executable("rg").is_none() {
        for name in ["rg.exe", "rg"] {
            let bundled = ctx
                .harness_root
                .join(".deep_agents")
                .join("tools")
                .join("rg")
                .join(name);
            if bundled.is_file()
                && let Some(dir) = bundled.parent()
            {
                let current = std::env::var("PATH").unwrap_or_default();
                let sep = if cfg!(windows) { ";" } else { ":" };
                env.push((
                    "PATH".to_string(),
                    if current.is_empty() {
                        dir.to_string_lossy().to_string()
                    } else {
                        format!("{}{sep}{current}", dir.to_string_lossy())
                    },
                ));
                break;
            }
        }
    }
    // Session environment overlay sits under per-spawn env (applied by
    // the daemon/local create paths after this base list).
    for (key, value) in ctx.session_env.iter() {
        env.push((key.clone(), value.clone()));
    }
    env
}

fn no_output(exit: Option<i64>) -> &'static str {
    if exit == Some(0) {
        "(no output, exit code 0)"
    } else {
        "(no output)"
    }
}

fn signal_number(name: &str) -> Option<i64> {
    Some(match name {
        "SIGHUP" => 1,
        "SIGINT" => 2,
        "SIGQUIT" => 3,
        "SIGILL" => 4,
        "SIGTRAP" => 5,
        "SIGABRT" | "SIGIOT" => 6,
        "SIGBUS" => 7,
        "SIGFPE" => 8,
        "SIGKILL" => 9,
        "SIGUSR1" => 10,
        "SIGSEGV" => 11,
        "SIGUSR2" => 12,
        "SIGPIPE" => 13,
        "SIGALRM" => 14,
        "SIGTERM" => 15,
        _ => return None,
    })
}

fn exit_code_text(exit: Option<i64>, signal: Option<&str>) -> String {
    if let Some(exit) = exit {
        return exit.to_string();
    }
    match signal.and_then(signal_number) {
        Some(number) => format!("{number} ({})", signal.unwrap_or_default()),
        None => match signal {
            Some(name) => format!("unknown ({name})"),
            None => "unknown".to_string(),
        },
    }
}

/// Upstream `ShellResult.notice`.
fn notice_text(
    exit: Option<i64>,
    signal: Option<&str>,
    timeout: bool,
    killed: Option<&str>,
    timeout_ms: Option<i64>,
) -> Option<String> {
    if let Some(killed) = killed {
        return Some(killed.to_string());
    }
    if timeout {
        let seconds = timeout_ms.map(|ms| ms / 1_000);
        return Some(format!(
            "Command timed out{}.\nExit code: {}",
            seconds
                .map(|s| format!(" after {s} seconds"))
                .unwrap_or_default(),
            exit_code_text(exit, signal)
        ));
    }
    if signal.is_some() || exit.is_some_and(|code| code != 0) {
        return Some(format!("Exit code: {}", exit_code_text(exit, signal)));
    }
    None
}

fn wall_time_seconds(record: &ShellRecord, end_ms: i64) -> f64 {
    ((end_ms - record.started_ms).max(0) as f64) / 1_000.0
}

fn background_text(record: &ShellRecord, timeout_ms: Option<i64>) -> String {
    let mut lines = vec![format!(
        "Command moved to the background (shell ID: {}).",
        record.id
    )];
    if let Some(pid) = record.pid {
        lines.push(format!("PID: {pid}"));
    }
    lines.push(format!("Output is streaming to: {}", record.file));
    if let Some(timeout) = timeout_ms {
        lines.push(String::new());
        lines.push(format!(
            "The command did not finish within its timeout of {} seconds and was moved to the background. Do not start another copy while it is running.",
            timeout / 1_000
        ));
    }
    lines.join("\n")
}

fn background_outcome(record: &ShellRecord, timeout_ms: Option<i64>) -> ToolOutcome {
    let text = background_text(record, timeout_ms);
    let instruction = background_instruction(crate::codemode::wait_offered());
    let content = format!("{text}\n\n{instruction}");
    let mut metadata = json!({
        "status": "running",
        "truncated": false,
        "shellID": record.id,
        "exitCode": Value::Null,
        "wallTimeSeconds": wall_time_seconds(record, crate::shell::now_ms_pub()),
        "fullOutputPath": record.file,
        "output": text,
    });
    if let Some(pid) = record.pid {
        metadata["pid"] = json!(pid);
    }
    ToolOutcome::ok(content).with_metadata(metadata)
}

pub fn finished_outcome(
    record: &ShellRecord,
    capture: Option<&crate::shell::Capture>,
    timeout_ms: Option<i64>,
) -> ToolOutcome {
    let output_text = capture
        .map(|capture| capture.output.clone())
        .unwrap_or_else(|| crate::shell::UNAVAILABLE_OUTPUT.to_string());
    let truncated = capture.is_some_and(|capture| capture.truncated);
    let killed = capture
        .and_then(|capture| capture.killed.clone())
        .or_else(|| record.killed.clone());
    let timeout = record.status == "timeout";
    let first = if output_text.is_empty() {
        no_output(record.exit).to_string()
    } else {
        output_text.clone()
    };
    let notice = notice_text(
        record.exit,
        record.signal.as_deref(),
        timeout,
        killed.as_deref(),
        timeout_ms,
    );
    let content = match &notice {
        Some(notice) => format!("{first}\n\n{notice}"),
        None => first,
    };
    let mut metadata = json!({
        "status": "completed",
        "truncated": truncated,
        "exitCode": record.exit.map(Value::from).unwrap_or(Value::Null),
        "wallTimeSeconds": wall_time_seconds(record, record.completed_ms.unwrap_or_else(crate::shell::now_ms_pub)),
        "output": output_text,
    });
    if let Some(exit) = record.exit {
        metadata["exit"] = json!(exit);
    }
    if let Some(signal) = &record.signal {
        metadata["signal"] = json!(signal);
    }
    if timeout {
        metadata["timeout"] = json!(true);
    }
    if killed.is_some() {
        metadata["killed"] = json!(true);
    }
    metadata["shellID"] = json!(record.id);
    if let Some(pid) = record.pid {
        metadata["pid"] = json!(pid);
    }
    if truncated {
        metadata["fullOutputPath"] = json!(record.file);
    }
    ToolOutcome::ok(content).with_metadata(metadata)
}

/// Upstream `ShellResult.interrupted` parts.
fn interrupted_parts(
    record: &ShellRecord,
    capture: Option<&crate::shell::Capture>,
) -> (String, String) {
    let stopping = if record.status == "running" {
        "; it is still being stopped"
    } else {
        ""
    };
    let stopped = format!(
        "Command interrupted by the user (shell ID: {}){stopping}.",
        record.id
    );
    match capture {
        None => (crate::shell::UNAVAILABLE_OUTPUT.to_string(), stopped),
        Some(capture) if capture.truncated => (capture.output.clone(), stopped),
        Some(capture) if capture.output.is_empty() => (
            String::new(),
            format!("[no output; output file: {}]\n\n{stopped}", record.file),
        ),
        Some(capture) => (
            capture.output.trim_end_matches('\n').to_string(),
            format!("[full output saved to {}]\n\n{stopped}", record.file),
        ),
    }
}

fn spawn_notify(
    manager: std::sync::Arc<ShellManager>,
    record: ShellRecord,
    hook: Option<crate::BackgroundHook>,
) {
    tokio::spawn(async move {
        let id = record.id.clone();
        let Ok(settled) = manager.wait(&id).await else {
            let _ = manager.release(&id).await;
            return;
        };
        let state = if settled.status == "killed" {
            "cancelled"
        } else {
            "completed"
        };
        let result = manager.result(&settled, Some(0)).await.ok();
        let text = if settled.status == "killed" {
            "Cancelled".to_string()
        } else {
            match &result.and_then(|r| r.capture) {
                Some(capture) => {
                    let finished = finished_outcome(&settled, Some(capture), None);
                    finished.content
                }
                None => crate::shell::UNAVAILABLE_OUTPUT.to_string(),
            }
        };
        if let Some(hook) = &hook {
            let rendered = format!(
                "<background-result kind=\"shell\" id=\"{}\" state=\"{}\" command=\"{}\">\n{}\n</background-result>",
                settled.id, state, settled.command, text
            );
            hook(rendered);
        }
        let _ = manager.release(&id).await;
    });
}

pub async fn shell(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return ToolOutcome::err("Error: shell requires command");
    };
    if command.trim().is_empty() {
        return ToolOutcome::err("Error: shell requires a non-empty command");
    }
    // Permission/sandbox preparation happens before anything spawns.
    let _prepared_workdir = match prepare(ctx, command).await {
        Ok(workdir) => workdir,
        Err(outcome) => return outcome,
    };
    let read_only_command = stark_policy::check_read_only(command).is_ok();
    let workdir = match resolve_workdir(
        ctx,
        args.get("workdir").and_then(Value::as_str),
        read_only_command,
    ) {
        Ok(path) => path,
        Err(error) => return ToolOutcome::err(format!("Error: {error}")),
    };
    if !workdir.exists() {
        return ToolOutcome::err(format!(
            "Error: Working directory does not exist: {}",
            workdir.display()
        ));
    }
    if !workdir.is_dir() {
        return ToolOutcome::err(format!(
            "Error: Working directory is not a directory: {}",
            workdir.display()
        ));
    }
    if ctx.cancel.is_cancelled() {
        return crate::cancelled_outcome("shell");
    }

    let join = crate::subagent_join_enabled();
    let persistent = join
        && args
            .get("persistent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if persistent && ctx.automation {
        return ToolOutcome::err("Persistent shells cannot be started inside automations.");
    }
    let background_arg = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || args
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || persistent;
    let requested_timeout = args
        .get("timeout")
        .and_then(Value::as_i64)
        .or_else(|| args.get("timeoutMs").and_then(Value::as_i64));
    // Upstream: background and Code Mode commands stop at their timeout;
    // a direct foreground timeout moves to the background instead. A
    // persistent shell has no timeout.
    let stops = background_arg || ctx.in_program;
    let timeout: i64 = if persistent {
        0
    } else if stops {
        requested_timeout.unwrap_or(0).max(0)
    } else {
        match requested_timeout {
            Some(value) if value > 0 => value,
            _ => DEFAULT_TIMEOUT_MS,
        }
    };
    let timeout_backgrounds = !stops;
    let service_timeout = if timeout_backgrounds { 0 } else { timeout };

    let manager = ShellManager::for_harness(&ctx.harness_root).await;
    let mut metadata = json!({"sessionID": ctx.chat_id});
    if background_arg {
        metadata["background"] = json!(true);
    }
    if persistent {
        metadata["persistent"] = json!(true);
    }
    let record = match manager
        .create(CreateShellInput {
            command: command.to_string(),
            cwd: workdir.clone(),
            timeout_ms: service_timeout,
            shell_program: None,
            compat: true,
            env_extra: tool_env(ctx),
            metadata,
            tool_call: None,
            session_id: Some(ctx.chat_id.clone()),
            call_id: None,
            retain: ctx.codemode_full(),
        })
        .await
    {
        Ok(record) => record,
        Err(error) => {
            return ToolOutcome::err_class(
                ToolErrorClass::Exec,
                format!("Unable to execute command: {command}: {error}"),
            );
        }
    };

    if background_arg {
        spawn_notify(manager.clone(), record.clone(), ctx.background_hook.clone());
        return background_outcome(&record, None);
    }

    // Foreground: race completion, user cancel, `session.background`,
    // and the move-to-background timeout (upstream `jobs.block` +
    // timeoutOption).
    enum Settled {
        Done,
        TimedOut,
        Backgrounded,
        Cancelled,
    }
    let wait_id = record.id.clone();
    let poll_id = record.id.clone();
    let poll_registry = crate::job_registry::JobRegistry::for_root(ctx.harness_root.clone());
    let manager_wait = manager.clone();
    let outcome = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Settled::Cancelled,
        _ = async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if poll_registry.is_backgrounded(&poll_id) {
                    break;
                }
            }
        } => Settled::Backgrounded,
        done = async {
            if timeout_backgrounds && timeout > 0 {
                tokio::select! {
                    biased;
                    _ = manager_wait.wait(&wait_id) => Settled::Done,
                    _ = tokio::time::sleep(Duration::from_millis(timeout as u64)) => Settled::TimedOut,
                }
            } else {
                manager_wait.wait(&wait_id).await.ok();
                Settled::Done
            }
        } => done,
    };
    match outcome {
        Settled::Cancelled => {
            let _ = manager.stop(&record.id, "killed").await;
            let result = manager.result(&record, Some(500)).await.ok();
            let (info, capture) = match &result {
                Some(result) => (result.info.clone(), result.capture.clone()),
                None => (record.clone(), None),
            };
            let (output, notice) = interrupted_parts(&info, capture.as_ref());
            let message = if output.is_empty() {
                notice.clone()
            } else {
                format!("{output}\n\n{notice}")
            };
            let truncated = capture.as_ref().is_some_and(|c| c.truncated);
            let _ = manager.release(&record.id).await;
            ToolOutcome::err_class(ToolErrorClass::Cancelled, message).with_metadata(json!({
                "interrupted": true,
                "truncated": truncated,
                "shellID": record.id,
                "notice": notice,
            }))
        }
        Settled::TimedOut => {
            let fresh = manager
                .get(&record.id)
                .await
                .unwrap_or_else(|_| record.clone());
            let _ = manager.timeout(&record.id, 0).await;
            spawn_notify(manager.clone(), fresh.clone(), ctx.background_hook.clone());
            background_outcome(&fresh, Some(timeout))
        }
        Settled::Backgrounded => {
            // `session.background` detached this wait (upstream
            // `Job.backgroundAll` releases the outer blocker).
            let fresh = manager
                .get(&record.id)
                .await
                .unwrap_or_else(|_| record.clone());
            spawn_notify(manager.clone(), fresh.clone(), ctx.background_hook.clone());
            background_outcome(&fresh, None)
        }
        Settled::Done => {
            let result = match manager.result(&record, Some(0)).await {
                Ok(result) => result,
                Err(ShellError::NotFound(_)) => {
                    return ToolOutcome::err_class(
                        ToolErrorClass::Exec,
                        format!(
                            "Unable to execute command: {command}: shell command {} is no longer available",
                            record.id
                        ),
                    );
                }
                Err(error) => {
                    return ToolOutcome::err_class(
                        ToolErrorClass::Exec,
                        format!("Unable to execute command: {command}: {error}"),
                    );
                }
            };
            let finished = finished_outcome(&result.info, result.capture.as_ref(), Some(timeout));
            let _ = manager.release(&record.id).await;
            finished
        }
    }
}

/// Legacy alias: pre-shell clients and configs call the tool `bash`.
#[allow(dead_code)]
pub async fn bash(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    shell(ctx, args).await
}

pub async fn job(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolOutcome::err("Error: job requires action");
    };
    let manager = ShellManager::for_harness(&ctx.harness_root).await;
    match action {
        "list" => {
            let shells = match manager.list_by_session(&ctx.chat_id, 50).await {
                Ok(shells) => shells,
                Err(error) => return ToolOutcome::err(format!("Error: {error}")),
            };
            if shells.is_empty() {
                return ToolOutcome::ok("No background jobs.".to_string());
            }
            let now = crate::shell::now_ms_pub();
            let lines: Vec<String> = shells
                .iter()
                .map(|record| {
                    let secs = (now - record.started_ms).max(0) / 1000;
                    format!(
                        "- {} (PID {}, {}, {}s) — {}",
                        record.id,
                        record.pid.unwrap_or(0),
                        record.status,
                        secs,
                        record.command
                    )
                })
                .collect();
            ToolOutcome::ok(lines.join("\n"))
        }
        "output" => {
            let Some(job_id) = args.get("job_id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: job output requires job_id");
            };
            if args.get("wait").and_then(Value::as_bool).unwrap_or(false) {
                let timeout = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000)
                    .min(3_600_000);
                let cancelled = tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => true,
                    _ = manager.wait(job_id) => false,
                    _ = tokio::time::sleep(Duration::from_millis(timeout)) => false,
                };
                if cancelled {
                    return crate::cancelled_outcome("job output");
                }
            }
            match manager.read_new_output(job_id, None).await {
                Ok(text) => ToolOutcome::ok(text),
                Err(ShellError::NotFound(_)) => {
                    ToolOutcome::err(format!("Error: unknown shell job '{job_id}'"))
                }
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "kill" => {
            let Some(job_id) = args.get("job_id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: job kill requires job_id");
            };
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("requested by the agent");
            match manager.stop(job_id, "killed").await {
                Ok(_) => {
                    ToolOutcome::ok(format!("[OK] Kill requested for job {job_id} ({reason})"))
                }
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        other => ToolOutcome::err(format!(
            "Error: unknown job action '{other}' (use list | output | kill)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::QuestionBroker;

    fn context(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir, "v2-shell", Arc::new(QuestionBroker::new()))
    }

    #[tokio::test]
    async fn denied_shell_never_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("permissions.json"),
            r#"{"permissions":[{"action":"bash","resource":"*","effect":"deny"}]}"#,
        )
        .unwrap();
        let ctx = context(dir.path()).with_harness_root(dir.path());
        let out = shell(&ctx, &json!({"command": "echo hi > marker.txt"})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("permissions.json"), "{}", out.content);
        assert!(!dir.path().join("marker.txt").exists());
    }

    #[tokio::test]
    async fn shell_runs_and_reports_output() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = shell(&ctx, &json!({"command": "printf 'hello\\n'"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "hello\n");
        let metadata = out.metadata.clone().expect("metadata");
        assert_eq!(metadata["exitCode"], 0);
        assert_eq!(metadata["status"], "completed");
        assert!(metadata["shellID"].as_str().unwrap().starts_with("sh_"));
    }

    // Non-Temp workspace: exercises the Windows AppContainer spawn path
    // (ContainerIo try_wait/kill/pumps). Temp workspaces decline the
    // container (see stark-sandbox appcontainer docs) and use pipes.
    #[cfg(windows)]
    #[tokio::test]
    async fn shell_runs_and_cancels_in_appcontainer_workspace() {
        use tokio_util::sync::CancellationToken;

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("stark-ds-ac-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cleanup = |dir: &std::path::Path| {
            let _ = std::fs::remove_dir_all(dir);
        };
        if !stark_sandbox::appcontainer::would_enforce(&stark_sandbox::for_workspace(&dir)) {
            eprintln!("skipping AppContainer shell test: backend unavailable");
            cleanup(&dir);
            return;
        }

        let ctx = context(&dir);
        let out = shell(&ctx, &json!({"command": "echo stark-ac-ok"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("stark-ac-ok"), "{}", out.content);
        assert_eq!(out.metadata.clone().unwrap()["exitCode"], 0);

        let cancel = CancellationToken::new();
        let ctx = context(&dir).with_cancel(cancel.clone());
        let task = tokio::spawn(async move { shell(&ctx, &json!({"command": "sleep 30"})).await });
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), task)
            .await
            .expect("cancelled container shell must return promptly")
            .expect("shell task");
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.class, Some(ToolErrorClass::Cancelled));
        cleanup(&dir);
    }

    #[tokio::test]
    async fn shell_nonzero_exit_is_notice_not_tool_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = shell(&ctx, &json!({"command": "printf 'boom\\n'; exit 3"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("boom"), "{}", out.content);
        assert!(out.content.contains("Exit code: 3"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["exitCode"], 3);
    }

    #[tokio::test]
    async fn missing_workdir_is_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = shell(&ctx, &json!({"command": "ls", "workdir": "missing-folder"})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("Working directory does not exist"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn background_shells_can_be_listed_read_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let started = shell(
            &ctx,
            &json!({
                "command": "sleep 10",
                "background": true
            }),
        )
        .await;
        assert!(!started.is_error, "{}", started.content);
        assert!(
            started.content.contains("moved to the background"),
            "{}",
            started.content
        );
        let metadata = started.metadata.clone().expect("metadata");
        let job_id = metadata["shellID"].as_str().unwrap().to_string();
        let listed = job(&ctx, &json!({"action": "list"})).await;
        assert!(!listed.is_error, "{}", listed.content);
        assert!(listed.content.contains(&job_id), "{}", listed.content);
        let read = job(&ctx, &json!({"action": "output", "job_id": job_id})).await;
        assert!(!read.is_error, "{}", read.content);
        let killed = job(&ctx, &json!({"action": "kill", "job_id": job_id})).await;
        assert!(!killed.is_error, "{}", killed.content);
    }

    #[tokio::test]
    async fn job_rejects_unknown_actions_and_missing_ids() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let unknown = job(&ctx, &json!({"action": "stop"})).await;
        assert!(unknown.is_error);
        let missing = job(&ctx, &json!({"action": "kill"})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("job_id"));
    }

    #[tokio::test]
    async fn shell_cancel_kills_the_foreground_command() {
        use tokio_util::sync::CancellationToken;

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let ctx = context(dir.path()).with_cancel(cancel.clone());
        let started = std::time::Instant::now();
        let task = tokio::spawn(async move { shell(&ctx, &json!({"command": "sleep 30"})).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("cancelled shell must return promptly")
            .expect("shell task");
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.class, Some(ToolErrorClass::Cancelled));
        assert!(
            outcome.content.contains("interrupted"),
            "{}",
            outcome.content
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn job_output_wait_is_cancel_safe() {
        use tokio_util::sync::CancellationToken;

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let ctx = context(dir.path()).with_cancel(cancel.clone());
        let started = shell(&ctx, &json!({"command": "sleep 30", "background": true})).await;
        assert!(!started.is_error, "{}", started.content);
        let job_id = started.metadata.unwrap()["shellID"]
            .as_str()
            .unwrap()
            .to_string();
        let waiting = {
            let ctx = ctx.clone();
            let job_id = job_id.clone();
            tokio::spawn(async move {
                job(
                    &ctx,
                    &json!({"action": "output", "job_id": job_id, "wait": true, "timeout_ms": 30_000}),
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
            .await
            .expect("cancelled wait must return promptly")
            .expect("wait task");
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.class, Some(ToolErrorClass::Cancelled));
        let _ = job(&ctx, &json!({"action": "kill", "job_id": job_id})).await;
    }
    #[tokio::test]
    async fn persistent_shells_are_gated_by_join_and_imply_background() {
        let _flags = crate::set_subagent_join_flag_for_test(true);
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let outcome = shell(
            &ctx,
            &json!({
                "command": "sleep 5",
                "timeout": 50,
                "persistent": true,
            }),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("moved to the background"),
            "{}",
            outcome.content
        );
        let metadata = outcome.metadata.clone().expect("metadata");
        assert_eq!(metadata["status"], json!("running"));
        let shell_id = metadata["shellID"].as_str().unwrap().to_string();
        let record = stark_store::ShellStore::open(dir.path())
            .await
            .unwrap()
            .get(&shell_id)
            .await
            .unwrap()
            .expect("shell record");
        assert_eq!(record.metadata["persistent"], json!(true));
        assert_eq!(record.status, "running");
        assert_eq!(
            record.timeout_deadline_ms, None,
            "persistent shells have no timeout"
        );
        let job = crate::job_registry::JobRegistry::for_root(dir.path().to_path_buf())
            .get(&shell_id)
            .expect("job row");
        assert!(job.persistent);
        let _ = job_tool_kill(&ctx, &shell_id).await;
    }

    async fn job_tool_kill(ctx: &ToolContext, shell_id: &str) -> ToolOutcome {
        job(ctx, &json!({"action": "kill", "job_id": shell_id})).await
    }

    #[tokio::test]
    async fn persistent_marker_is_ignored_when_join_flag_is_off() {
        let _flags = crate::set_subagent_join_flag_for_test(false);
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let outcome = shell(
            &ctx,
            &json!({
                "command": "printf 'foreground-ok\\n'",
                "persistent": true,
            }),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("foreground-ok"),
            "{}",
            outcome.content
        );
        let metadata = outcome.metadata.expect("metadata");
        assert_eq!(metadata["status"], json!("completed"));
        assert!(metadata.get("fullOutputPath").is_none());
    }

    #[tokio::test]
    async fn persistent_shells_are_refused_inside_automations() {
        let _flags = crate::set_subagent_join_flag_for_test(true);
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).with_automation(true);
        let outcome = shell(
            &ctx,
            &json!({
                "command": "sleep 5",
                "persistent": true,
            }),
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "Persistent shells cannot be started inside automations."
        );
        let records = stark_store::ShellStore::open(dir.path())
            .await
            .unwrap()
            .list_by_session("v2-shell", 10)
            .await
            .unwrap();
        assert!(records.is_empty());
    }
}
