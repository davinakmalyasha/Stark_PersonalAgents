//! Code Mode on OpenCode v2 semantics: a confined psychoscript program (Bun
//! sidecar) that scripts Stark tool calls and composes their results.
//!
//! The model gets one `execute` tool instead of many round-trips. The program
//! can read/search several files, compute over the results, edit, and return
//! one compact value. Intermediate tool output never enters the conversation.
//!
//! Every nested call runs through [`crate::dispatch`] with the executing run's
//! [`ToolContext`] (approvals, plan guard, MCP, process manager). OpenCode's
//! `fetch`/`path`/`Bun` globals run in the confined sidecar, but every host
//! operation crosses back to Rust for the same permission and plan guards.
//!
//! Long scripts follow OpenCode's job contract: with `full_codemode`,
//! foreground blocks up to `timeout` (default 2 minutes); slower scripts move
//! to the background and report through `<background-result kind="codemode"
//! ...>` follow-ups.

pub mod catalog;
pub mod extensions;
pub mod input_blocks;
pub mod instructions;
pub mod jobs;
pub mod schema;
pub mod snapshots;
pub mod tool_output;
pub mod worker;

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{ToolContext, ToolErrorClass, ToolOutcome};

pub use jobs::{BLOCK_TIMEOUT_MS, JobStatus};
use worker::{WorkerManager, WorkerToolDef};

/// The Code Mode dispatcher tool (OpenCode `execute`).
pub const EXECUTE_TOOL: &str = "execute";

/// OpenCode `FullInput` timeout description (`2 * 60 * 1_000`).
const TIMEOUT_DESCRIPTION: &str = "Optional time in milliseconds to wait for the script before moving it to the background (default 120000). The script keeps running in the background after that; it is never stopped. With `background: true` the call returns immediately instead.";
const BACKGROUND_DESCRIPTION: &str = "Start the script in the background and return its job ID at once, for work you don't need to wait on.";

/// Flat dispatch name -> dotted program path (`mcp__srv__tool` -> `srv.tool`).
/// Built-ins keep their flat name (they never contain `.`).
pub fn to_program_name(flat: &str) -> String {
    match flat.strip_prefix("mcp__") {
        Some(rest) => rest.split("__").collect::<Vec<_>>().join("."),
        None => flat.to_string(),
    }
}

/// Dotted program path -> flat dispatch name (`srv.tool` -> `mcp__srv__tool`).
/// Names without a dot are built-ins and pass through unchanged; the
/// built-in `opencode.*` namespace also passes through (only MCP server
/// namespaces flatten to `mcp__server__tool`).
pub fn to_dispatch_name(dotted: &str) -> String {
    if dotted.starts_with("opencode.") {
        dotted.to_string()
    } else if dotted.contains('.') {
        format!("mcp__{}", dotted.replace('.', "__"))
    } else {
        dotted.to_string()
    }
}

/// Tools that are single required strings in OpenCode's Code Mode catalog
/// (`tools.patch(patchText: string)`). `apply_patch` is Stark's internal key.
const FREEFORM_TOOLS: &[&str] = &["patch", "apply_patch"];

pub fn is_freeform(dispatch_name: &str) -> bool {
    FREEFORM_TOOLS.contains(&dispatch_name)
}

/// Tool definitions for the worker, from the run's program catalog. Deferred
/// MCP tools stay out: the program discovers them through `search`.
pub fn tool_defs_for_context(ctx: &ToolContext) -> Vec<WorkerToolDef> {
    let mut defs = Vec::new();
    let mut seen = HashSet::new();
    for spec in crate::program_specs_for_context(ctx) {
        let Some(name) = spec
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !seen.insert(name.to_string()) {
            continue;
        }
        let description = spec
            .get("function")
            .and_then(|function| function.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("Stark tool")
            .to_string();
        let input_schema = spec
            .get("function")
            .and_then(|function| function.get("parameters"))
            .cloned()
            .unwrap_or(json!({"type": "object"}));
        let full = ctx.codemode_full();
        defs.push(WorkerToolDef {
            name: to_program_name(name),
            description,
            input_schema,
            freeform: is_freeform(name),
            // `read`/`websearch` are idempotent in their full variants;
            // most lookup tools register idempotent always (upstream
            // `codemode: { idempotent: true }` options).
            idempotent: program_tool_idempotent(name, full)
                || crate::mcp::tool_idempotent_global(name),
        });
    }
    // Deterministic runtime identity: the worker caches runtimes by this list.
    defs.sort_by(|left, right| left.name.cmp(&right.name));
    defs
}

/// Program tools registered `codemode.idempotent` at the pinned reference.
/// `read`/`websearch` opt in only under `full_codemode`; the rest always.
fn program_tool_idempotent(name: &str, full: bool) -> bool {
    matches!(
        name,
        "opencode.worktree_list"
            | "opencode.models"
            | "opencode.session.search"
            | "opencode.session.read"
            | "opencode.list_mcp_resources"
            | "opencode.read_mcp_resource"
            | "artifact_read"
            | "opencode.artifact_read"
            | "opencode.list_mcp_events"
            | "list_mcp_events"
            | "automation_list"
            | "machine_list"
    ) || (full && matches!(name, "read" | "websearch"))
}

/// OpenCode `CodeModeTool.catalog`: the same inventory in the same order.
pub fn catalog_for_specs(specs: &[Value], full: bool) -> Vec<catalog::CatalogItem> {
    let mut pinned: HashSet<String> = always_pinned_program_tools()
        .iter()
        .map(|name| to_program_name(name))
        .collect();
    if full {
        pinned.extend(
            pinned_program_tools()
                .iter()
                .map(|name| to_program_name(name)),
        );
    }
    // Upstream inventory namespaces carry descriptions (MCP server
    // instructions); they render as the `// …` suffix on namespace lines.
    let mut namespace_descriptions = crate::mcp::codemode_namespace_descriptions();
    for (name, description) in crate::plugin_namespace_descriptions() {
        namespace_descriptions.insert(name, description);
    }
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for spec in specs {
        let Some(name) = spec
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !seen.insert(name.to_string()) {
            continue;
        }
        let description = spec
            .get("function")
            .and_then(|function| function.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = spec
            .get("function")
            .and_then(|function| function.get("parameters"))
            .cloned()
            .unwrap_or(json!({"type": "object"}));
        let program_name = to_program_name(name);
        // Stark tools return model-facing text (or null for empty results).
        let output_schema = json!({"type": ["string", "null"]});
        let namespace = program_name.split('.').next().unwrap_or(&program_name);
        // The tool's declared namespace wins over the flat name
        // segment (a namespace literally named like the flat tool
        // name must not shadow the tool's own namespace).
        let declared_namespace = crate::dynamic_tool_namespace(name);
        let declared_description = declared_namespace.as_ref().and_then(|declared| {
            namespace_descriptions.get(declared).or_else(|| {
                namespace_descriptions
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(declared))
                    .map(|(_, value)| value)
            })
        });
        let namespace_description = declared_description
            .or_else(|| namespace_descriptions.get(namespace))
            .or_else(|| {
                namespace_descriptions
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(namespace))
                    .map(|(_, value)| value)
            })
            .cloned();
        items.push(catalog::CatalogItem {
            path: program_name.clone(),
            description,
            signature: schema::tool_signature(
                &program_name,
                &input_schema,
                &output_schema,
                is_freeform(name),
            ),
            pinned: pinned.contains(&to_program_name(name)),
            namespace_description,
        });
    }
    items
}

/// Prompt section for an agent turn. Rendered in Rust from the worker-shaped
/// catalog so no sidecar round-trip sits on the prompt path; signatures are
/// byte-identical to the worker's runtime (see `schema` tests).
pub fn render_catalog_for_specs(specs: &[Value], full: bool) -> String {
    let items = catalog_for_specs(specs, full);
    let catalog = catalog::build(&items);
    instructions::render(&catalog)
}

/// Program tools pinned only under `full_codemode` (OpenCode core
/// shell/file/search tools add `pinned: true` in their full variants).
pub fn pinned_program_tools() -> Vec<&'static str> {
    vec!["shell", "read", "edit", "write", "patch", "websearch"]
}

/// Program tools pinned in Code Mode regardless of `full_codemode`
/// (upstream always pins these: generation, cross-session create/move,
/// worktrees).
pub fn always_pinned_program_tools() -> Vec<&'static str> {
    vec![
        "generate_image",
        "generate_video",
        "opencode.session.move",
        "opencode.session.create",
        "opencode.worktree_create",
        "opencode.worktree_list",
        "opencode.worktree_remove",
    ]
}

/// OpenCode `description(full, repl, wait)`, byte-for-byte.
pub fn execute_description(full: bool, repl: bool, wait: bool) -> String {
    let mut lines = vec![
        if full {
            "Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose results."
        } else {
            "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results."
        }
        .to_string(),
        "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper."
            .to_string(),
        "The `sessionID` global is the calling session's ID.".to_string(),
        if repl {
            "Persistent REPL: top-level variables, functions and classes persist across calls (redeclarable, no `globalThis` needed).\nReturned values and logs enter conversation context; variables stay in the REPL. Keep intermediate results in variables, process them programmatically, and return only what you need for the next decision. Inspect stored results in subsequent calls instead of repeating work."
        } else {
            "Each call is a fresh program; nothing carries over from earlier calls."
        }
        .to_string(),
        if full {
            "`fetch` does HTTP; `Bun.file`, `Bun.write` and `Bun.Glob` replace Node's `fs`. No imports or timers (no `setTimeout` or sleep). All other external access is via `tools`."
        } else {
            "`fetch` does HTTP. No imports, direct filesystem access or timers (no `setTimeout` or sleep). All other external access is via `tools`."
        }
        .to_string(),
        "Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don't infer or normalize names; keep bracket notation like `tools.<namespace>[\"tool-name\"](input)`."
            .to_string(),
        "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result."
            .to_string(),
        "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order."
            .to_string(),
    ];
    if full {
        lines.extend(
            [
                if wait {
                    "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. Until it finishes, do other work, or call the top-level `wait` tool when you have nothing else to do to block and get its result. Don't poll, sleep, or run it again."
                } else {
                    "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. You will be notified when it finishes. Don't poll, sleep, or run it again."
                },
                "Put multi-line text in an input block and read it as `inputs.<name>`; nothing in it needs escaping. Pick a tag absent from the text and close with a line of just that tag, not a comment; for a trailing newline, leave an empty line before it.",
                "// @input: readme <<'END'",
                "Run `npm run ${task}` from C:\\work\\app",
                "END",
                "await tools.write({ path: \"README.md\", content: inputs.readme })",
                "A multi-line command works the same way: `tools.shell({ command: inputs.cmd })`.",
            ]
            .into_iter()
            .map(str::to_string),
        );
    }
    lines.join("\n")
}

/// OpenCode `CodeMode.Input` / `CodeModeTool.FullInput` as the provider-facing
/// JSON Schema. Effect's `toJsonSchemaDocument(..., { onExcessProperty:
/// "error" })` emits `additionalProperties: false`; execute dispatch rejects
/// excess arguments the same way.
pub fn execute_parameters(full: bool) -> Value {
    let mut properties = Map::new();
    properties.insert("code".to_string(), json!({"type": "string"}));
    if full {
        properties.insert(
            "timeout".to_string(),
            json!({
                "type": "integer",
                "maximum": 9_007_199_254_740_991u64,
                "exclusiveMinimum": 0,
                "description": TIMEOUT_DESCRIPTION,
            }),
        );
        properties.insert(
            "background".to_string(),
            json!({"type": "boolean", "description": BACKGROUND_DESCRIPTION}),
        );
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": ["code"],
        "additionalProperties": false,
    })
}

/// Upstream `waitOffered(flags)`: wait is registered only with full Code
/// Mode + explicit `codemode_wait` opt-in, and suppressed while
/// `subagent_join` is enabled.
pub fn wait_offered() -> bool {
    stark_config::flags::enabled("full_codemode")
        && stark_config::flags::enabled("codemode_wait")
        && !crate::subagent_join_enabled()
}

/// The `execute` function definition for one agent turn.
pub fn execute_spec(mode: &crate::Mode) -> Value {
    let wait = mode.full && wait_offered();
    json!({
        "type": "function",
        "function": {
            "name": EXECUTE_TOOL,
            "description": execute_description(mode.full, mode.repl, wait),
            "parameters": execute_parameters(mode.full),
        }
    })
}

pub async fn handle(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(code) = args.get("code").and_then(Value::as_str) else {
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            "Error: execute requires a 'code' string",
        );
    };
    let full = ctx.codemode_full();
    let allowed: &[&str] = if full {
        &["code", "timeout", "background"]
    } else {
        &["code"]
    };
    if let Some(object) = args.as_object()
        && let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str()))
    {
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            format!("Error: unexpected execute argument '{unknown}'"),
        );
    }
    let background = if full {
        match args.get("background") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return ToolOutcome::err_class(
                    ToolErrorClass::Args,
                    "Error: execute background must be a boolean",
                );
            }
        }
    } else {
        false
    };
    let timeout_ms = if full {
        match args.get("timeout") {
            None | Some(Value::Null) => BLOCK_TIMEOUT_MS,
            Some(value) => match value.as_u64() {
                Some(timeout) if timeout > 0 && timeout <= 9_007_199_254_740_991 => timeout,
                _ => {
                    return ToolOutcome::err_class(
                        ToolErrorClass::Args,
                        "Error: execute timeout must be a positive integer",
                    );
                }
            },
        }
    } else {
        BLOCK_TIMEOUT_MS
    };

    // Upstream `prepare`: input blocks come out before the program runs;
    // a duplicate or unclosed block is a failed execute result, not a
    // transport error.
    let parsed = match input_blocks::parse(code) {
        Ok(parsed) => parsed,
        Err(message) => {
            return result_outcome(
                worker::WorkerExecuteResult {
                    text: message,
                    error: true,
                    suspended: false,
                    tool_calls: Vec::new(),
                    files: Vec::new(),
                },
                &ctx.harness_root,
            );
        }
    };
    let request = worker::ExecuteRequest {
        code: parsed.code,
        full,
        agents: ctx.codemode.agents,
        repl: ctx.codemode.repl,
        inputs: parsed.inputs,
        collision: parsed.collision,
    };

    let defs = Arc::new(tool_defs_for_context(ctx));
    let manager = match ctx.worker_manager.clone() {
        Some(manager) => manager,
        // Tests and ad-hoc contexts get a disposable worker; production
        // agents attach the shared manager in stark-core.
        None => WorkerManager::local(&ctx.harness_root),
    };
    let initialized = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return crate::cancelled_outcome(EXECUTE_TOOL),
        result = manager.initialize(&defs) => result,
    };
    if let Err(error) = initialized {
        return ToolOutcome::err_class(
            ToolErrorClass::Transport,
            format!("code mode worker error: {error}"),
        );
    }
    if ctx.cancel.is_cancelled() {
        return crate::cancelled_outcome(EXECUTE_TOOL);
    }
    let prepared = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return crate::cancelled_outcome(EXECUTE_TOOL),
        result = manager.prepare() => result,
    };
    let inner = match prepared {
        Ok(inner) => inner,
        Err(error) => {
            return ToolOutcome::err_class(
                ToolErrorClass::Transport,
                format!("code mode worker error: {error}"),
            );
        }
    };

    let run_id = jobs::new_job_id();
    // A script's own token. Stop cancels it only while the call is still
    // foreground; once a script moves to the background OpenCode leaves it
    // running.
    let script_cancel = CancellationToken::new();
    // The worker's nested calls are already inside a program. Mark the host
    // context so `dispatch` runs the real tool instead of repairing the call
    // into another implicit `execute` (which would prepend `<tool-repair>` to
    // the program's result).
    let mut script_ctx = ctx.clone().with_in_program(true);
    script_ctx.cancel = script_cancel.clone();

    // Full-mode scripts are jobs from the start (upstream launches every
    // full script as a job): a handoff suspends them and the next server
    // resumes from the snapshot. Plain-mode runs are never jobs.
    let job_manager = jobs::JobManager::for_root(&ctx.harness_root);
    let meta = job_meta(ctx, full);
    if full {
        job_manager.start_if_absent(&run_id, &ctx.chat_id, meta.clone());
    }

    if background {
        job_manager.start_if_absent(&run_id, &ctx.chat_id, meta);
        let join = spawn_execute(
            manager.clone(),
            inner.clone(),
            run_id.clone(),
            script_ctx,
            request,
            defs.clone(),
        );
        spawn_background_join(
            join,
            job_manager,
            run_id.clone(),
            ctx.background_hook.clone(),
        );
        return background_outcome(&run_id, jobs::background_started_text(&run_id));
    }

    let mut join = spawn_execute(
        manager.clone(),
        inner.clone(),
        run_id.clone(),
        script_ctx,
        request,
        defs.clone(),
    );
    let poll_registry = crate::job_registry::JobRegistry::for_root(ctx.harness_root.clone());
    let poll_id = run_id.clone();
    let (completed, session_backgrounded) = if full {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => (None, false),
            result = &mut join => (Some(result), false),
            _ = async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if poll_registry.is_backgrounded(&poll_id) {
                        break;
                    }
                }
            } => (None, true),
            _ = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => (None, false),
        }
    } else {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => (None, false),
            result = &mut join => (Some(result), false),
        }
    };
    match completed {
        Some(Ok(Ok(result))) => {
            if full && !result.suspended {
                finish_foreground_job(&job_manager, &run_id, &result);
            }
            result_outcome(result, &ctx.harness_root)
        }
        Some(Ok(Err(error))) => {
            if full {
                job_manager.finish(&run_id, jobs::JobStatus::Error, None, Some(error.clone()));
                job_manager.mark_delivered(&run_id);
            }
            if error == "CANCELLED" {
                manager.forget(&run_id).await;
                return crate::cancelled_outcome(EXECUTE_TOOL);
            }
            ToolOutcome::err_class(
                ToolErrorClass::Transport,
                format!("code mode worker error: {error}"),
            )
        }
        Some(Err(join_error)) => ToolOutcome::err_class(
            ToolErrorClass::Transport,
            format!("code mode worker task failed: {join_error}"),
        ),
        None => {
            if ctx.cancel.is_cancelled() {
                if full {
                    job_manager.finish(
                        &run_id,
                        jobs::JobStatus::Cancelled,
                        None,
                        Some("cancelled".to_string()),
                    );
                    job_manager.mark_delivered(&run_id);
                }
                script_cancel.cancel();
                manager.cancel(&run_id).await;
                return crate::cancelled_outcome(EXECUTE_TOOL);
            }
            // Foreground timed out (or `session.background` released the
            // wait): adopt the still-running execution instead of
            // starting a second one (OpenCode: it is never stopped). The
            // script keeps its own token, so a later Stop cannot kill it.
            job_manager.start_if_absent(&run_id, &ctx.chat_id, meta);
            spawn_background_join(
                join,
                job_manager,
                run_id.clone(),
                ctx.background_hook.clone(),
            );
            let moved = if session_backgrounded {
                jobs::backgrounded_text(&run_id)
            } else {
                jobs::background_moved_text(
                    &run_id,
                    (timeout_ms != jobs::BLOCK_TIMEOUT_MS).then_some(timeout_ms),
                )
            };
            background_outcome(&run_id, moved)
        }
    }
}

/// Spawn one worker execution on an already-prepared worker. `execute_on`
/// does not lazily start the sidecar, so the future is `Send`.
fn spawn_execute(
    manager: Arc<WorkerManager>,
    inner: Arc<worker::WorkerInner>,
    run_id: String,
    ctx: ToolContext,
    request: worker::ExecuteRequest,
    tools: Arc<Vec<WorkerToolDef>>,
) -> tokio::task::JoinHandle<Result<worker::WorkerExecuteResult, String>> {
    tokio::spawn(async move {
        // Keep the manager alive for the whole script: background scripts and
        // in-flight tool calls rely on its child/registry.
        manager
            .execute_on(inner, &run_id, &ctx, &request, &tools)
            .await
    })
}

fn spawn_background_join(
    join: tokio::task::JoinHandle<Result<worker::WorkerExecuteResult, String>>,
    job_manager: Arc<jobs::JobManager>,
    run_id: String,
    hook: Option<crate::BackgroundHook>,
) {
    tokio::spawn(async move {
        let result = match join.await {
            Ok(result) => result,
            Err(error) => Err(format!("code mode worker task failed: {error}")),
        };
        finish_background(&job_manager, &run_id, result, hook.as_ref());
    });
}

fn finish_background(
    job_manager: &Arc<jobs::JobManager>,
    run_id: &str,
    result: Result<worker::WorkerExecuteResult, String>,
    hook: Option<&crate::BackgroundHook>,
) {
    // A suspended run keeps its job row: the snapshot owns its result now.
    if matches!(&result, Ok(result) if result.suspended) {
        return;
    }
    match result {
        Ok(result) => {
            // OpenCode `CodeModeJob` truncates the job text before it stores
            // the result or renders the completion notice.
            let truncated = tool_output::truncate(
                &result.text,
                &tool_output::directory(job_manager.harness_root()),
            );
            let status = if result.error {
                JobStatus::Error
            } else {
                JobStatus::Completed
            };
            let (output, error) = if result.error {
                (None, Some(truncated.text))
            } else {
                (Some(truncated.text), None)
            };
            job_manager.finish(run_id, status, output, error);
        }
        Err(error) => {
            job_manager.finish(run_id, JobStatus::Error, None, Some(error));
        }
    }
    if let (Some(info), Some(hook)) = (job_manager.get(run_id), hook) {
        hook(jobs::completion_message(&info));
        job_manager.mark_delivered(run_id);
    }
}

fn background_outcome(run_id: &str, text: String) -> ToolOutcome {
    ToolOutcome::ok(text).with_metadata(json!({"jobID": run_id}))
}

fn job_meta(ctx: &ToolContext, full: bool) -> jobs::JobMeta {
    let names = |set: &Option<Arc<std::collections::HashSet<String>>>| {
        set.as_ref().map(|set| {
            let mut names: Vec<String> = set.iter().cloned().collect();
            names.sort();
            names
        })
    };
    jobs::JobMeta {
        cwd: ctx.current_dir().to_string_lossy().to_string(),
        scope: ctx.scope.clone(),
        access: ctx.access.clone(),
        mode: ctx.mode.clone(),
        full,
        agents: ctx.codemode.agents,
        repl: ctx.codemode.repl,
        subagent: ctx.codemode.subagent,
        allowed_tools: names(&ctx.allowed_tools),
        mcp_servers: names(&ctx.mcp_servers),
    }
}

fn finish_foreground_job(
    job_manager: &Arc<jobs::JobManager>,
    run_id: &str,
    result: &worker::WorkerExecuteResult,
) {
    let status = if result.error {
        jobs::JobStatus::Error
    } else {
        jobs::JobStatus::Completed
    };
    job_manager.finish(run_id, status, Some(result.text.clone()), None);
    job_manager.mark_delivered(run_id);
}

/// Resumes one suspended background job after a server restart (upstream
/// `waitSaved`): rebuilds the run's tool context from its persisted launch
/// meta, refuses snapshots from another worker build, and continues the
/// program from the saved state. The snapshot is spent on resume.
pub async fn resume_code_mode_job(
    harness_root: &std::path::Path,
    job: &jobs::JobInfo,
) -> Result<worker::WorkerExecuteResult, String> {
    let Some(saved) = snapshots::read(harness_root, &job.id) else {
        return Err(snapshots::lost_text(&job.id));
    };
    if saved.header.fingerprint != snapshots::RUN_STATE_FORMAT {
        snapshots::remove(harness_root, &job.id);
        return Err(snapshots::lost_text(&job.id));
    }
    let state = &saved.header.state;
    let suspended = worker::SuspendedRun {
        state_base64: {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(&saved.bytes)
        },
        rows: state
            .get("toolCalls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        files: state
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        call_seq: state.get("callSeq").and_then(Value::as_u64).unwrap_or(0),
    };
    let workspace = if job.cwd.is_empty() {
        harness_root.to_path_buf()
    } else {
        std::path::PathBuf::from(&job.cwd)
    };
    let mut ctx = ToolContext::new(
        workspace,
        job.chat_id.clone(),
        Arc::new(crate::QuestionBroker::new()),
    )
    .with_harness_root(harness_root.to_path_buf())
    .with_scope(if job.scope.is_empty() {
        "developer".to_string()
    } else {
        job.scope.clone()
    })
    .with_access(if job.access.is_empty() {
        "write"
    } else {
        &job.access
    })
    .with_mode(if job.mode.is_empty() {
        "build".to_string()
    } else {
        job.mode.clone()
    })
    .with_allowed_tools(job.allowed_tools.clone())
    .with_mcp_servers(job.mcp_servers.clone())
    .with_codemode(
        crate::Mode {
            full: job.full,
            agents: job.agents,
            repl: job.repl,
            subagent: job.subagent,
        },
        true,
    )
    .with_in_program(true);
    let manager = WorkerManager::for_chat(harness_root, &job.chat_id);
    ctx = ctx.with_worker_manager(manager.clone());
    let defs = Arc::new(tool_defs_for_context(&ctx));
    manager.initialize(&defs).await?;
    let inner = manager.prepare().await?;
    let result = manager
        .resume_on(inner, &job.id, &ctx, &suspended, &defs)
        .await;
    // The snapshot is spent once resumed, whatever the outcome.
    snapshots::remove(harness_root, &job.id);
    result
}

/// Resumes a suspended job and settles its durable row (upstream
/// `waitSaved` + `completeBackground`): `Ok(Some(notice))` carries the
/// completion message to deliver, `Ok(None)` means the run suspended again
/// and stays running, `Err(notice)` means the snapshot was lost or foreign
/// and the row was finished with the `lost` error (notice attached).
pub async fn resume_and_finish_code_mode_job(
    harness_root: &std::path::Path,
    job: &jobs::JobInfo,
) -> Result<Option<String>, String> {
    let job_manager = jobs::JobManager::for_root(harness_root);
    let result = match resume_code_mode_job(harness_root, job).await {
        Ok(result) => result,
        Err(error) => {
            job_manager.finish(&job.id, jobs::JobStatus::Error, None, Some(error.clone()));
            let finished = job_manager.get(&job.id).unwrap_or_else(|| jobs::JobInfo {
                id: job.id.clone(),
                chat_id: job.chat_id.clone(),
                status: jobs::JobStatus::Error,
                error: Some(error.clone()),
                ..jobs::JobInfo::default()
            });
            return Err(jobs::completion_message(&finished));
        }
    };
    if result.suspended {
        return Ok(None);
    }
    let truncated = tool_output::truncate(&result.text, &tool_output::directory(harness_root));
    let status = if result.error {
        jobs::JobStatus::Error
    } else {
        jobs::JobStatus::Completed
    };
    let (output, error) = if result.error {
        (None, Some(truncated.text))
    } else {
        (Some(truncated.text), None)
    };
    job_manager.finish(&job.id, status, output, error);
    let finished = job_manager.get(&job.id);
    Ok(finished.as_ref().map(jobs::completion_message))
}

/// OpenCode returns program failures as normal tool results with
/// `metadata.error = true`; only transport failures are tool errors.
fn result_outcome(
    result: worker::WorkerExecuteResult,
    harness_root: &std::path::Path,
) -> ToolOutcome {
    let truncated = tool_output::truncate(&result.text, &tool_output::directory(harness_root));
    // Upstream `ExecuteOutput` metadata is exactly
    // `{toolCalls, error?, files?}`; output truncation happens at the
    // registry layer without extra keys.
    let mut metadata = json!({
        "toolCalls": result.tool_calls,
    });
    if result.error {
        metadata["error"] = Value::Bool(true);
    }
    if !result.files.is_empty() {
        metadata["files"] = Value::Array(result.files);
    }
    ToolOutcome::ok(truncated.text).with_metadata(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_names_round_trip() {
        assert_eq!(to_program_name("read"), "read");
        assert_eq!(
            to_program_name("mcp__github__get_issue"),
            "github.get_issue"
        );
        assert_eq!(to_program_name("mcp__srv__a__b"), "srv.a.b");
        assert_eq!(to_dispatch_name("read"), "read");
        assert_eq!(
            to_dispatch_name("github.get_issue"),
            "mcp__github__get_issue"
        );
        assert_eq!(
            to_dispatch_name("opencode.list_mcp_events"),
            "opencode.list_mcp_events"
        );
        assert_eq!(to_dispatch_name("srv.a.b"), "mcp__srv__a__b");
    }

    #[test]
    fn execute_specs_match_opencode() {
        let base = execute_spec(&crate::Mode::PLAIN);
        assert_eq!(
            base["function"]["description"],
            execute_description(false, false, false)
        );
        assert!(
            base["function"]["parameters"]["properties"]
                .get("timeout")
                .is_none()
        );
        assert!(
            base["function"]["parameters"]["properties"]
                .get("max_tool_calls")
                .is_none()
        );
        assert_eq!(
            base["function"]["parameters"]["additionalProperties"],
            json!(false)
        );

        let full = execute_spec(&crate::Mode {
            full: true,
            agents: false,
            repl: false,
            subagent: false,
        });
        assert!(
            full["function"]["description"]
                .as_str()
                .unwrap()
                .starts_with(
                    execute_description(true, false, false)
                        .split('\n')
                        .next()
                        .unwrap()
                )
        );
        assert_eq!(
            full["function"]["parameters"]["properties"]["timeout"]["exclusiveMinimum"],
            json!(0)
        );
        assert_eq!(
            full["function"]["parameters"]["properties"]["timeout"]["maximum"],
            json!(9_007_199_254_740_991u64)
        );
        assert_eq!(
            full["function"]["parameters"]["properties"]["background"]["type"],
            json!("boolean")
        );
        assert!(
            full["function"]["description"]
                .as_str()
                .unwrap()
                .contains("Don't poll")
        );
    }

    #[test]
    fn execute_parameters_match_the_effect_json_schema() {
        assert_eq!(
            execute_parameters(false),
            json!({
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "required": ["code"],
                "additionalProperties": false
            })
        );
        assert_eq!(
            execute_parameters(true),
            json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string"},
                    "timeout": {
                        "type": "integer",
                        "maximum": 9_007_199_254_740_991u64,
                        "exclusiveMinimum": 0,
                        "description": "Optional time in milliseconds to wait for the script before moving it to the background (default 120000). The script keeps running in the background after that; it is never stopped. With `background: true` the call returns immediately instead."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Start the script in the background and return its job ID at once, for work you don't need to wait on."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            })
        );
    }

    #[test]
    fn execute_contract_text_matches_opencode_source() {
        let fixture: Value =
            serde_json::from_str(include_str!("testdata/opencode_execute_contract.json")).unwrap();
        assert_eq!(
            execute_description(false, false, false),
            fixture["description"]["base"].as_str().unwrap()
        );
        assert_eq!(
            execute_description(true, false, false),
            fixture["description"]["full"].as_str().unwrap()
        );
        assert_eq!(
            execute_description(false, true, false),
            fixture["description"]["repl"].as_str().unwrap()
        );
        assert_eq!(
            execute_description(true, true, false),
            fixture["description"]["full_repl"].as_str().unwrap()
        );
        assert_eq!(
            execute_description(true, false, true),
            fixture["description"]["full_wait"].as_str().unwrap()
        );
        assert_eq!(
            execute_description(true, true, true),
            fixture["description"]["full_repl_wait"].as_str().unwrap()
        );
        assert_eq!(
            TIMEOUT_DESCRIPTION,
            fixture["timeout_description"].as_str().unwrap()
        );
        assert_eq!(
            BACKGROUND_DESCRIPTION,
            fixture["background_description"].as_str().unwrap()
        );
    }

    #[test]
    fn execute_parameters_match_the_opencode_effect_schema() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../stark-providers/testdata/opencode_freeform_sequence.json"
        ))
        .unwrap();
        assert_eq!(execute_parameters(false), fixture["execute_schema"]["base"]);
        assert_eq!(execute_parameters(true), fixture["execute_schema"]["full"]);
    }
}
