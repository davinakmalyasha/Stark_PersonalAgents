mod approvals;
pub mod artifacts;
mod browser;
mod changes;
mod checkpoint;
mod codemode;
mod dfd;
mod docs;
mod ds_fs;
mod ds_session;
pub mod ds_shell;
mod ds_web;
pub mod formatter;
mod head_tail;
mod images;
mod inventory;
pub mod job_registry;
mod mcp;
pub mod mcp_events;
pub mod opencode_tools;
mod patch;
mod paths;
mod permissions;
pub mod persistent_pty;
mod personal;
mod processes;
pub mod pty;
mod questions;
mod read;
pub mod retention;
mod screen;
pub mod search;
pub mod shell;
pub mod shell_select;
mod skills;
mod todo;
mod tool_repair;
mod truncate;
mod verify;
pub mod webfetch;

use std::collections::{BTreeMap, HashMap, HashSet};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use stark_contract::{PlanItem, ToolSpecFile};
use tokio_util::sync::CancellationToken;

pub use approvals::ApprovalCache;
pub use browser::{
    BrowserDesktopBridge, BrowserDesktopError, browser_preview, set_browser_desktop_bridge,
};
pub use checkpoint::{Checkpoint, RestoreReport, SnapshotGroup};
pub use codemode::catalog::CatalogItem as CodeModeCatalogItem;
pub use codemode::instructions as codemode_instructions;
pub use codemode::jobs::{
    JobInfo as CodeModeJobInfo, JobManager as CodeModeJobManager, JobNotice,
    JobStatus as CodeModeJobStatus, acknowledge_notice as acknowledge_code_mode_notice,
    notice_id as code_mode_notice_id, recover_notices as recover_code_mode_notices,
    recover_resumable_jobs as recover_resumable_code_mode_jobs,
};
pub use codemode::snapshots::sweep as sweep_code_mode_snapshots;
pub use codemode::worker::suspend_code_mode_jobs;
pub use codemode::worker::{WorkerManager, runtime_status as code_mode_runtime_status};
pub use codemode::{
    catalog_for_specs as code_mode_catalog_for_specs,
    execute_description as code_mode_execute_description,
    resume_and_finish_code_mode_job as resume_code_mode_job_and_finish, resume_code_mode_job,
};
pub use docs::preview_document;
pub use images::{InlineImage, collect_inline_images, is_image_mime, mime_for_ext};
pub use inventory::{
    INVENTORY, is_codemode, is_implemented, is_plan_write, is_program, is_read_blocked,
};
pub use permissions::{
    PermissionAskError, PermissionAskInput, PermissionAskResult, PermissionAsker, doom_loop_gate,
    gate,
};
pub use persistent_pty::{
    PersistentOptions, PersistentPtyService, PtyServiceError, PtyServiceResult,
};
pub use stark_sandbox::{ApprovalPolicy, SandboxMode, SandboxProfile};

/// Prompt line stating the requested sandbox mode and the real backend.
pub fn sandbox_prompt_line(workspace: &Path) -> String {
    SandboxProfile::from_env(workspace).prompt_line()
}

/// Like [`sandbox_prompt_line`], but the agent's file-access mode wins over
/// the process default. A read-only Orchestrator must not be told it has
/// workspace-write access.
pub fn sandbox_prompt_line_for(workspace: &Path, access: &str) -> String {
    let mut profile = SandboxProfile::from_env(workspace);
    if access == "read" {
        profile.mode = SandboxMode::ReadOnly;
    }
    profile.prompt_line()
}

/// Startup log line for the server.
pub fn sandbox_status(workspace: &Path) -> String {
    SandboxProfile::from_env(workspace).prompt_line()
}
pub use ds_fs::instruction_dir_key;
pub use mcp::configured_servers;
pub use mcp::mcp_instruction_summaries;
pub use mcp::{
    McpBusHook, McpManager, OAuthAttemptState, ServerConfig as McpServerConfig, WsClientTransport,
    app_view, init as init_mcp, mcp_integration_id, parse_command_arguments, search_tools,
    set_mcp_bus_hook,
};
pub use processes::{ProcessManager, ProcessStatus};
pub use questions::QuestionBroker;
pub use retention::{RetentionPolicy, RetentionReport, free_bytes, sweep_harness};
pub use screen::{
    PendingImage, ScreenBridge, drain_images, latest_continuous_image, queue_image, screen_bridge,
};
pub use skills::{
    ResolvedSkill, SkillEntry, SkillResolveError, SkillSummary, catalog_block_for,
    catalog_block_for_agent, catalog_entries, resolve_skill_invocation, skill, skill_names,
    skill_summaries,
};
pub use todo::todowrite;
pub use verify::{AcceptanceVerdict, CriterionStatus, CriterionVerdict, evaluate_acceptance};

/// Tool membership and guard flags live in [`inventory`]: one `ToolMeta`
/// entry per tool derives the implemented set, the plan-write guard, and the
/// read-only guard. The frozen wire schema stays in
/// `backend-rs/specs/tool-specs.json`.
pub const MCP_EAGER_LIMIT: usize = 8;

static CONTRACT: OnceLock<ToolSpecFile> = OnceLock::new();

/// OpenCode `CodeModeTool.Mode` (`packages/core/src/codemode/tool.ts`):
/// decided per session from flags and policy in `context.ts select` —
/// `full` requires `full_codemode` and an available `execute`, `repl`
/// requires full, `subagent` marks a child session under REPL. Plain mode
/// keeps core tools direct and catalogs only the long tail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    pub full: bool,
    pub agents: bool,
    pub repl: bool,
    pub subagent: bool,
}

/// Delivers a finished background Code Mode script as a follow-up message
/// (`<background-result kind="codemode" ...>`). Stark-core wires the run's
/// `on_job_done` hook here; the worker never blocks on it.
#[cfg(test)]
static JOIN_FLAG_TEST_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
static JOIN_FLAG_TEST_OVERRIDE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

#[cfg(test)]
pub(crate) struct JoinFlagGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for JoinFlagGuard {
    fn drop(&mut self) {
        JOIN_FLAG_TEST_OVERRIDE.store(-1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) fn set_subagent_join_flag_for_test(enabled: bool) -> JoinFlagGuard {
    let lock = JOIN_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    JOIN_FLAG_TEST_OVERRIDE.store(
        if enabled { 1 } else { 0 },
        std::sync::atomic::Ordering::SeqCst,
    );
    JoinFlagGuard { _lock: lock }
}

pub(crate) fn subagent_join_enabled() -> bool {
    #[cfg(test)]
    {
        let value = JOIN_FLAG_TEST_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst);
        if value >= 0 {
            return value == 1;
        }
    }
    stark_config::flags::enabled("subagent_join")
}

pub type BackgroundHook = Arc<dyn Fn(String) + Send + Sync>;

/// Host implementation for Code Mode `agent()`/`agent.start()`/`llm()`
/// (upstream `CodeModeAgents.Implementation`): stark-core wires its
/// subagent machinery + provider here. Errors prefixed `LIMIT:` mark a
/// usage/rate limit (upstream `CallError.limit`).
pub type CodemodeAgentsHook = Arc<
    dyn Fn(
            String,
            serde_json::Value,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>,
        > + Send
        + Sync,
>;
pub type AuditHook = Arc<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// One in-process API call for Code Mode `opencode://` fetch (upstream
/// `CodeModeApi.Interface.fetch`): the server provides the real router.
#[derive(Debug, Clone)]
pub struct ApiFetchRequest {
    pub method: String,
    /// API path + query, e.g. `/api/session?x=1` (already substituted).
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ApiFetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub type ApiFetchHook = Arc<
    dyn Fn(
            ApiFetchRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ApiFetchResponse, String>> + Send>,
        > + Send
        + Sync,
>;

static API_FETCH_HOOK: std::sync::OnceLock<ApiFetchHook> = std::sync::OnceLock::new();

/// Registers this process's API router for `opencode://` fetch. One server
/// runs per process; later installs are ignored.
pub fn install_api_fetch_hook(hook: ApiFetchHook) {
    let _ = API_FETCH_HOOK.set(hook);
}

/// The registered in-process API hook, if the server installed one.
pub fn api_fetch_hook() -> Option<ApiFetchHook> {
    API_FETCH_HOOK.get().cloned()
}

/// Failure from the cross-session host (`opencode.session.create` /
/// `opencode.session.prompt`). Mirrors upstream's `ToolFailure` distinction:
/// explicit model-facing failures pass through unwrapped, everything else is
/// wrapped by the tool's fixed message.
#[derive(Debug, Clone)]
pub enum CrossSessionError {
    /// Upstream `ToolFailure`: already model-facing, passed through unchanged.
    Message(String),
    /// Infrastructure failure; the tool wraps it with its fixed message.
    Wrapped(String),
}

/// Host implementation for cross-session tools: the server resolves agents
/// and models, creates chats, and delivers prompts through the run manager
/// (stark-tools cannot depend on stark-core's registry or the server state).
/// `operation` is `"create"` or `"prompt"`; the returned value is JSON.
pub type CrossSessionHook = Arc<
    dyn Fn(
            String,
            serde_json::Value,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<serde_json::Value, CrossSessionError>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

static CROSS_SESSION_HOOK: OnceLock<Mutex<Option<CrossSessionHook>>> = OnceLock::new();

/// Installs the server's cross-session host hook (last install wins; tests
/// replace it between cases).
pub fn set_cross_session_hook(hook: CrossSessionHook) {
    let cell = CROSS_SESSION_HOOK.get_or_init(|| Mutex::new(None));
    *cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
}

/// The registered cross-session host hook, if any.
pub fn cross_session_hook() -> Option<CrossSessionHook> {
    CROSS_SESSION_HOOK
        .get()
        .and_then(|cell| cell.lock().ok().and_then(|guard| guard.clone()))
}

impl Mode {
    /// Upstream `CodeModeTool.plain`.
    pub const PLAIN: Mode = Mode {
        full: false,
        agents: false,
        repl: false,
        subagent: false,
    };
}

/// Canonical scope for Code Mode policy. Mirrors the compatibility aliases in
/// `stark_core::agents` (`stark-tools` cannot depend on `stark-core`), so old
/// sessions and configs carrying a removed scope keep that scope's behavior
/// instead of silently falling back to `Off`.
pub fn canonical_code_mode_scope(scope: &str) -> &str {
    match scope.trim().to_ascii_lowercase().as_str() {
        "coder" | "dev" | "coding" | "engineer" => "developer",
        _ => scope.trim(),
    }
}

/// Whether the frozen contract for this scope exposes `execute` at all.
fn scope_supports_execute(scope: &str) -> bool {
    contract()
        .scope_map
        .get(&canonical_code_mode_scope(scope).to_ascii_lowercase())
        .is_some_and(|tools| tools.iter().any(|tool| tool == "execute"))
}

/// Upstream `Tool.codeModeAvailable(policy)`: the session policy leaves
/// `execute` reachable. Stark's policy is the agent's effective tool set:
/// an explicit `execute` in the tool list, or a scope whose contract
/// includes it. Custom agents have no frozen contract scope; their
/// explicit `execute` entry is the policy.
pub fn execute_available(scope: &str, has_execute: bool) -> bool {
    scope_supports_execute(scope) || has_execute
}

/// Whether an explicit tool-name list contains the Code Mode capability.
pub fn has_execute_tool(tools: &[String]) -> bool {
    tools
        .iter()
        .any(|tool| tool.trim().eq_ignore_ascii_case("execute"))
}

#[derive(Clone)]
pub struct ToolContext {
    pub workspace: PathBuf,
    /// Session working directory (Zone 1 runtime context). Relative paths in
    /// v2 tools resolve from here; the workspace root stays the containment
    /// boundary for old tools and checkpoints.
    pub cwd: Arc<Mutex<PathBuf>>,
    /// Files observed with `read` in this run. DeepSeek's fs policy requires
    /// a read before an existing file can be written or edited.
    pub read_paths: Arc<Mutex<HashSet<PathBuf>>>,
    pub workspace_id: String,
    pub chat_id: String,
    pub questions: Arc<QuestionBroker>,
    pub processes: Arc<ProcessManager>,
    pub checkpoint: Option<Arc<Checkpoint>>,
    pub approvals: Arc<ApprovalCache>,
    pub harness_root: PathBuf,
    pub scope: String,
    pub mode: String,
    /// Session model reference (`provider/model#variant`), for
    /// generate resolution preference. `None` in unit contexts.
    pub model: Option<String>,
    /// Agent depth. Subagents run with non-interactive approvals.
    pub depth: u32,
    /// "read" blocks writes at dispatch; "write"/"worktree" allow them.
    pub access: String,
    /// OpenCode `CodeModeTool.Mode` for this run (flags + policy, decided
    /// where the run context is built). In full mode, program-capable tools
    /// leave the direct surface and direct calls are repaired into execute.
    pub codemode: Mode,
    /// Upstream `codeModeAvailable(policy)`: execute is reachable under
    /// this agent's tool policy. Unavailable means no `execute` tool and
    /// every tool direct.
    pub codemode_available: bool,
    /// True while dispatching a tool call made from inside a `execute`
    /// program. The direct-call gate ignores program tools in this mode.
    pub in_program: bool,
    /// True for `ctx.tool.call` nested invocations: the Code Mode
    /// partition gates do not apply (upstream nested calls run
    /// the snapshot directly).
    pub nested_call: bool,
    /// True for the bottom-of-chain original call: skip override
    /// resolution for this name (prevents wrapper recursion).
    pub skip_tool_override: bool,
    /// MCP tools activated by `tool_search` for this run. Large MCP catalogs
    /// are deferred: only these names are sent to the provider.
    pub active_mcp: Arc<Mutex<HashSet<String>>>,
    /// Optional per-agent allowlist. `None` keeps the scope contract; `Some`
    /// is enforced both when advertising tools and at dispatch time.
    pub allowed_tools: Option<Arc<HashSet<String>>>,
    /// Optional per-agent skill allowlist. `None` means every discovered
    /// skill; `Some(empty)` disables skill loading even if the tool is listed.
    pub allowed_skills: Option<Arc<HashSet<String>>>,
    /// Optional pinned SHA-256 per skill name.
    pub allowed_skill_hashes: Option<Arc<HashMap<String, String>>>,
    /// Optional per-agent MCP server allowlist (`["github"]`). Tool names are
    /// shaped `mcp__<server>__<tool>`.
    pub mcp_servers: Option<Arc<HashSet<String>>>,
    pub code_delta: Option<Arc<dyn Fn(stark_contract::Delta) + Send + Sync>>,
    /// Durable, model-invisible security audit sink. Best-effort: a sink
    /// failure must never block a tool.
    pub audit_hook: Option<AuditHook>,
    /// Shared Code Mode worker manager for this harness. Production runs set
    /// this in `stark-core`; tests and one-shot contexts leave it `None` and
    /// get a disposable worker (killed on drop).
    pub worker_manager: Option<Arc<crate::WorkerManager>>,
    /// Receives a finished background `execute` script as a follow-up message.
    /// Set from the run's `on_job_done` hook; `None` in tests drops it.
    pub background_hook: Option<BackgroundHook>,
    /// Code Mode agents host implementation; `None` means agent()/llm()
    /// are unavailable in this session (upstream no registration).
    pub codemode_agents_hook: Option<CodemodeAgentsHook>,
    /// Canonical permission service asker (upstream
    /// `Permission.Service`); `None` keeps the legacy
    /// permissions.json + question-broker gate path.
    pub permission_asker: Option<Arc<dyn permissions::PermissionAsker>>,
    /// Assistant message id of the current tool call (upstream
    /// `Tool.Context.messageID`), stamped by dispatch for permission
    /// request `source` attribution.
    pub message_id: Option<String>,
    /// Tool call id of the current call (upstream `Tool.Context.id`).
    pub tool_call_id: Option<String>,
    /// Optional attached desktop-browser request bridge (upstream
    /// `experimental.browser` RPC command/result path). `None` uses the
    /// process-global bridge installed by the server, else native CLI.
    pub browser_desktop: Option<Arc<dyn browser::BrowserDesktopBridge>>,
    /// Cancels cancel-safe tools when the user stops the run. Tools that
    /// mutate files are deliberately not wrapped: Stop must never leave a
    /// half-written file. Codex kills the process group of a cancelled exec
    /// (`core/src/exec.rs`); this is the same contract for Stark tools.
    pub cancel: CancellationToken,
    /// Synthetic instruction injections discovered by file reads
    /// (upstream `SessionInstructions.discover` publishes a durable
    /// synthetic message). The runner drains this before the next step,
    /// records each item to the rollout, and replays it as a user message.
    pub synthetic_sink: Arc<Mutex<Vec<SyntheticInstruction>>>,
    /// Per-session environment overlay (upstream `session.environment`),
    /// merged under per-spawn env in shell spawns.
    pub session_env: Arc<std::collections::BTreeMap<String, String>>,
    /// Directory keys whose instruction files were already injected this
    /// session (upstream's in-flight claim set, seeded from history).
    pub injected_instruction_dirs: Arc<Mutex<HashSet<String>>>,
    /// True when this run was admitted by an automation (`context.automation`
    /// upstream). Persistent shells are refused inside automations.
    pub automation: bool,
}

/// One discovered instruction injection: rendered text, the durable
/// description (`Loaded …`), and source paths.
#[derive(Clone, Debug)]
pub struct SyntheticInstruction {
    pub text: String,
    pub description: String,
    pub paths: Vec<String>,
}

impl ToolContext {
    pub fn new(
        workspace: impl Into<PathBuf>,
        chat_id: impl Into<String>,
        questions: Arc<QuestionBroker>,
    ) -> Self {
        let workspace = workspace.into();
        Self {
            harness_root: workspace.clone(),
            cwd: Arc::new(Mutex::new(workspace.clone())),
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            workspace,
            workspace_id: "default".to_string(),
            chat_id: chat_id.into(),
            questions,
            processes: Arc::new(ProcessManager::new()),
            checkpoint: None,
            approvals: Arc::new(ApprovalCache::new()),
            scope: "agent".to_string(),
            mode: "build".to_string(),
            model: None,
            depth: 0,
            access: "write".to_string(),
            codemode: Mode::PLAIN,
            codemode_available: false,
            in_program: false,
            nested_call: false,
            skip_tool_override: false,
            active_mcp: Arc::new(Mutex::new(HashSet::new())),
            allowed_tools: None,
            allowed_skills: None,
            allowed_skill_hashes: None,
            mcp_servers: None,
            code_delta: None,
            audit_hook: None,
            worker_manager: None,
            background_hook: None,
            codemode_agents_hook: None,
            permission_asker: None,
            message_id: None,
            tool_call_id: None,
            browser_desktop: None,
            cancel: CancellationToken::new(),
            synthetic_sink: Arc::new(Mutex::new(Vec::new())),
            injected_instruction_dirs: Arc::new(Mutex::new(HashSet::new())),
            session_env: Arc::new(std::collections::BTreeMap::new()),
            automation: false,
        }
    }

    /// Session working directory (upstream `SessionCwd.current`):
    /// relative tool paths resolve from here.
    pub fn with_permission_asker(
        mut self,
        asker: Option<Arc<dyn permissions::PermissionAsker>>,
    ) -> Self {
        self.permission_asker = asker;
        self
    }

    pub fn with_browser_desktop(
        mut self,
        bridge: Option<Arc<dyn browser::BrowserDesktopBridge>>,
    ) -> Self {
        self.browser_desktop = bridge;
        self
    }

    /// Stamps the current tool call's assistant message and call id
    /// (upstream `Permission.invocation` source attribution).
    pub fn with_call_source(
        mut self,
        message_id: impl Into<String>,
        tool_call_id: impl Into<String>,
    ) -> Self {
        self.message_id = Some(message_id.into());
        self.tool_call_id = Some(tool_call_id.into());
        self
    }

    pub fn with_cwd(self, cwd: impl Into<PathBuf>) -> Self {
        *self.cwd.lock().unwrap_or_else(|p| p.into_inner()) = cwd.into();
        self
    }

    pub fn with_automation(mut self, automation: bool) -> Self {
        self.automation = automation;
        self
    }

    pub fn with_session_env(mut self, env: std::collections::BTreeMap<String, String>) -> Self {
        self.session_env = Arc::new(env);
        self
    }

    pub fn with_synthetic_sink(mut self, sink: Arc<Mutex<Vec<SyntheticInstruction>>>) -> Self {
        self.synthetic_sink = sink;
        self
    }

    pub fn with_injected_instruction_dirs(mut self, dirs: Vec<String>) -> Self {
        self.injected_instruction_dirs = Arc::new(Mutex::new(dirs.into_iter().collect()));
        self
    }

    pub fn with_checkpoint(mut self, checkpoint: Arc<Checkpoint>) -> Self {
        self.checkpoint = Some(checkpoint);
        self
    }

    pub fn with_harness_root(mut self, harness_root: impl Into<PathBuf>) -> Self {
        self.harness_root = harness_root.into();
        self
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.model = (!model.is_empty()).then_some(model);
        self
    }

    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.workspace_id = workspace_id.into();
        self
    }

    pub fn with_mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = mode.into();
        self
    }

    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_access(mut self, access: impl Into<String>) -> Self {
        self.access = access.into();
        self
    }

    pub fn with_codemode(mut self, codemode: Mode, available: bool) -> Self {
        self.codemode = codemode;
        self.codemode_available = available;
        self
    }

    fn codemode_full(&self) -> bool {
        self.codemode.full
    }

    pub fn with_in_program(mut self, in_program: bool) -> Self {
        self.in_program = in_program;
        self
    }

    pub fn with_nested_call(mut self, nested_call: bool) -> Self {
        self.nested_call = nested_call;
        self
    }

    pub fn with_skip_tool_override(mut self, skip: bool) -> Self {
        self.skip_tool_override = skip;
        self
    }

    pub fn with_allowed_tools(mut self, allowed: Option<Vec<String>>) -> Self {
        self.allowed_tools = allowed.map(|names| {
            Arc::new(
                names
                    .into_iter()
                    .map(|name| name.to_ascii_lowercase())
                    .collect(),
            )
        });
        self
    }

    pub fn with_allowed_skills(mut self, allowed: Option<Vec<String>>) -> Self {
        self.allowed_skills = allowed.map(|names| {
            Arc::new(
                names
                    .into_iter()
                    .map(|name| name.to_ascii_lowercase())
                    .collect(),
            )
        });
        self
    }

    pub fn with_allowed_skill_hashes(mut self, hashes: Option<BTreeMap<String, String>>) -> Self {
        self.allowed_skill_hashes = hashes.map(|hashes| {
            Arc::new(
                hashes
                    .into_iter()
                    .map(|(name, hash)| {
                        (
                            name.trim().to_ascii_lowercase(),
                            hash.trim()
                                .trim_start_matches("sha256:")
                                .to_ascii_lowercase(),
                        )
                    })
                    .filter(|(name, hash)| !name.is_empty() && !hash.is_empty())
                    .collect(),
            )
        });
        self
    }

    pub fn with_audit_hook(mut self, hook: Option<AuditHook>) -> Self {
        self.audit_hook = hook;
        self
    }

    pub fn audit_event(&self, kind: &str, subject: &str, detail: serde_json::Value) {
        if let Some(hook) = &self.audit_hook {
            hook(kind, subject, detail);
        }
    }

    pub fn with_mcp_servers(mut self, servers: Option<Vec<String>>) -> Self {
        self.mcp_servers = servers.map(|names| {
            Arc::new(
                names
                    .into_iter()
                    .map(|name| name.to_ascii_lowercase())
                    .collect(),
            )
        });
        self
    }

    /// Share the run's cancellation token. Direct dispatch and tests keep a
    /// fresh, never-cancelled token.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    fn tool_allowed(&self, name: &str) -> bool {
        // The dispatcher is infrastructure, not an optional tool: when Code
        // Mode is on, `tools: ["read"]` must not silently hide the only way
        // to call `read`. Turn Code Mode off instead.
        if name == "execute" && self.codemode_available {
            return true;
        }
        // MCP tools are governed by the server allowlist, not the tool list:
        // `tools: ["read"]` + `mcp: ["github"]` must still expose GitHub tools.
        if name.starts_with("mcp__") {
            if let Some(servers) = &self.mcp_servers {
                let server = name
                    .trim_start_matches("mcp__")
                    .split("__")
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                return servers.contains(&server);
            }
            return true;
        }
        if let Some(allowed) = &self.allowed_tools {
            let wanted = name.to_ascii_lowercase();
            let shell_alias = (wanted == "shell" && allowed.contains("bash"))
                || (wanted == "bash" && allowed.contains("shell"));
            if !allowed.contains(&wanted) && !shell_alias {
                return false;
            }
        }
        true
    }

    pub fn with_code_delta(
        mut self,
        delta: Arc<dyn Fn(stark_contract::Delta) + Send + Sync>,
    ) -> Self {
        self.code_delta = Some(delta);
        self
    }

    /// Drop the inner-call timeline callback. Used by the implicit repair
    /// path so an auto-wrapped direct call shows one timeline row, not two.
    pub fn without_code_delta(mut self) -> Self {
        self.code_delta = None;
        self
    }

    pub fn with_background_hook(mut self, hook: Option<BackgroundHook>) -> Self {
        self.background_hook = hook;
        self
    }

    pub fn with_codemode_agents_hook(mut self, hook: Option<CodemodeAgentsHook>) -> Self {
        self.codemode_agents_hook = hook;
        self
    }

    pub fn with_worker_manager(mut self, manager: Arc<crate::WorkerManager>) -> Self {
        self.worker_manager = Some(manager);
        self
    }

    pub fn current_dir(&self) -> PathBuf {
        self.cwd
            .lock()
            .map(|cwd| cwd.clone())
            .unwrap_or_else(|_| self.workspace.clone())
    }

    pub fn set_current_dir(&self, path: impl Into<PathBuf>) {
        if let Ok(mut cwd) = self.cwd.lock() {
            *cwd = path.into();
        }
    }

    pub fn mark_read(&self, path: impl Into<PathBuf>) {
        if let Ok(mut paths) = self.read_paths.lock() {
            paths.insert(path.into());
        }
    }

    pub fn was_read(&self, path: &Path) -> bool {
        self.read_paths
            .lock()
            .map(|paths| paths.contains(path))
            .unwrap_or(false)
    }
}

/// Why a call failed, so the harness can append the right repair hint instead
/// of one generic nudge. Mirrors Codex's split between argument rejection,
/// policy denial, exec failure, and transport failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolErrorClass {
    /// Wrong or missing arguments: retry with corrected arguments.
    Args,
    /// Unknown, removed, or unimplemented tool.
    Unknown,
    /// Policy/scope/approval denial: retrying unchanged fails identically.
    Blocked,
    /// Timed out: narrow the work or resume the session/job.
    Timeout,
    /// Transport or process failure below the tool (MCP stdio, CLI, network).
    Transport,
    /// Command ran and exited non-zero: read the output, fix the command.
    Exec,
    /// Tool ran and reported a failure: read the message before retrying.
    Tool,
    /// The user stopped the run. The turn ends; do not retry the call.
    Cancelled,
}

impl ToolErrorClass {
    /// One-line, model-actionable repair guidance. Codex keeps this in the
    /// tool result so the next sample sees it even after compaction.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Args => {
                "Fix the argument names/values against the schema and retry; the same call will fail the same way."
            }
            Self::Unknown => {
                "This tool does not exist in this scope. Use tool_search for MCP tools or pick a listed built-in; do not call it again."
            }
            Self::Blocked => {
                "A policy blocked this call. Changing the arguments will not help unless the request itself changes; ask the user once, or work another way."
            }
            Self::Timeout => {
                "Timed out. Reduce the work size, raise timeout, or resume the existing session/job instead of repeating the call."
            }
            Self::Transport => {
                "The layer below the tool failed, not the request. Retry once; if it fails again, check the server/process status and report it."
            }
            Self::Exec => {
                "The command exited non-zero. Read the output above, fix the command or environment, and change what you run next."
            }
            Self::Tool => {
                "The tool reported a failure. Read the message before retrying; repeating the identical call is not a retry strategy."
            }
            Self::Cancelled => {
                "The user stopped this run. Do not retry the call; wait for their next instruction."
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    pub plan: Option<BTreeMap<String, Vec<PlanItem>>>,
    pub children: Vec<Value>,
    /// Structured result data for clients (file diffs, tool-call rows, …).
    /// Never sent to the model; it rides the tool-finished delta.
    pub metadata: Option<Value>,
    /// Failure class for harness-side repair guidance (`None` on success).
    pub class: Option<ToolErrorClass>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            exit_code: None,
            plan: None,
            children: Vec::new(),
            metadata: None,
            class: None,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            exit_code: None,
            plan: None,
            children: Vec::new(),
            metadata: None,
            class: None,
        }
    }

    /// Typed failure: the harness can append the class's repair hint.
    pub fn err_class(class: ToolErrorClass, content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            exit_code: None,
            plan: None,
            children: Vec::new(),
            metadata: None,
            class: Some(class),
        }
    }

    pub fn with_code(content: impl Into<String>, is_error: bool, exit_code: Option<i32>) -> Self {
        Self {
            content: content.into(),
            is_error,
            exit_code,
            plan: None,
            children: Vec::new(),
            metadata: None,
            class: None,
        }
    }

    pub fn with_class(mut self, class: ToolErrorClass) -> Self {
        self.class = Some(class);
        self
    }

    pub fn with_plan(mut self, plan: BTreeMap<String, Vec<PlanItem>>) -> Self {
        self.plan = Some(plan);
        self
    }

    pub fn with_children(mut self, children: Vec<Value>) -> Self {
        self.children = children;
        self
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

/// A tool stopped by the user. The run loop notices `ctx.cancel` and ends the
/// turn through its abort path, so this result is only visible to callers that
/// dispatch a tool directly.
pub fn cancelled_outcome(tool: &str) -> ToolOutcome {
    ToolOutcome::err_class(
        ToolErrorClass::Cancelled,
        format!("[CANCELLED] {tool} stopped because the run was cancelled."),
    )
}

/// Race a cancel-safe tool against the run's cancellation token.
///
/// Only use this for tools whose future can be dropped without corrupting
/// state: shell jobs (killed explicitly), the browser CLI and MCP calls
/// (`kill_on_drop` / server survives), and status waits. File writes and patch
/// application are never wrapped.
pub(crate) async fn cancelable<F>(ctx: &ToolContext, tool: &str, future: F) -> ToolOutcome
where
    F: std::future::Future<Output = ToolOutcome>,
{
    if ctx.cancel.is_cancelled() {
        return cancelled_outcome(tool);
    }
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => cancelled_outcome(tool),
        outcome = future => outcome,
    }
}

pub fn contract() -> &'static ToolSpecFile {
    CONTRACT.get_or_init(|| {
        ToolSpecFile::from_json_str(include_str!("../../../specs/tool-specs.json"))
            .expect("frozen tool contract must parse")
    })
}

pub fn tool_specs() -> Vec<Value> {
    tool_specs_for("build")
}

pub fn tool_specs_for(mode: &str) -> Vec<Value> {
    tool_specs_for_scope(mode, "agent")
}

pub fn tool_specs_for_scope(mode: &str, scope: &str) -> Vec<Value> {
    tool_specs_for_scope_with_access(mode, scope, "write")
}

pub fn tool_specs_for_scope_with_access(mode: &str, scope: &str, access: &str) -> Vec<Value> {
    tool_specs_for_run_with_code_mode(
        mode,
        scope,
        access,
        &HashSet::new(),
        None,
        None,
        Mode::PLAIN,
    )
}

/// Like [`tool_specs_for_scope_with_access`] but honors MCP deferral: when a
/// scope has more than [`MCP_EAGER_LIMIT`] MCP tools, only the ones activated
/// by `tool_search` are sent.
/// The unfiltered surface for a scope, before Code Mode hiding.
fn visible_specs_for_run(
    mode: &str,
    scope: &str,
    access: &str,
    active_mcp: &HashSet<String>,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
) -> Vec<Value> {
    // Compatibility aliases ("coder", "dev", ...) resolve to the canonical
    // built-in before the contract lookup.
    let scope = canonical_code_mode_scope(scope.trim()).to_ascii_lowercase();
    let allowed = contract().scope_map.get(&scope);
    let agent_allowed: Option<HashSet<String>> = allowed_tools.map(|names| {
        names
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });
    let mcp_allowed: Option<HashSet<String>> = mcp_servers.map(|names| {
        names
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });
    let read_only = access == "read";
    // The v2 developer surface keeps the tool catalog stable across
    // plan/build for prefix-cache reuse; writes are blocked at dispatch.
    // Older scopes keep the legacy filter.
    let plan_filter = mode == "plan" && scope.as_str() != "developer";
    let mut specs: Vec<Value> = contract()
        .tools
        .iter()
        .filter(|tool| {
            // A custom scope only has tools through its explicit ACL. Never
            // fall through to the whole inventory when that ACL is missing.
            (allowed.is_some() || agent_allowed.is_some() || scope == "agent")
                && tool.exposed
                && is_implemented(tool.name.as_str())
                // Upstream registers session search/read only while the
                // sqlite_fts flag is on.
                && ((tool.name != "opencode.session.search"
                    && tool.name != "opencode.session.read")
                    || stark_config::flags::enabled("sqlite_fts"))
                // Upstream registers the cross-session tools for local
                // sessions unconditionally (the old session_tools flag was
                // removed), and artifact tools only while the artifacts flag
                // is on.
                && (!tool.name.starts_with("artifact_")
                    || stark_config::flags::enabled("artifacts"))
                && allowed.is_none_or(|names| names.contains(&tool.name))
                && agent_allowed
                    .as_ref()
                    .is_none_or(|names| names.contains(&tool.name.to_ascii_lowercase()))
                && !(plan_filter && is_plan_write(tool.name.as_str()))
                && !(read_only && is_read_blocked(tool.name.as_str()))
                // Upstream registers `cancel` only while full_codemode is
                // enabled, and `wait` only when waitOffered holds
                // (full_codemode && codemode_wait && !subagent_join).
                && (tool.name != "cancel" || stark_config::flags::enabled("full_codemode"))
                && (tool.name != "wait" || codemode::wait_offered())
        })
        .map(|tool| {
            let mut spec = json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            });
            if tool.name == "run_command"
                && let Some(properties) = spec
                    .pointer_mut("/function/parameters/properties")
                    .and_then(Value::as_object_mut)
            {
                properties.insert(
                    "tty".to_string(),
                    json!({
                        "type": "boolean",
                        "description": "Allocate a ConPTY for interactive commands (Windows)."
                    }),
                );
                properties.insert(
                    "yield_time_ms".to_string(),
                    json!({
                        "type": "integer",
                        "description": "Return a session ID if the command is still running after this many ms (250-30000). Omit to block up to timeout."
                    }),
                );
                properties.insert(
                    "sandbox_permissions".to_string(),
                    json!({
                        "type": "string",
                        "enum": ["use_default", "require_escalated"],
                        "description": "Request user approval before running this command."
                    }),
                );
                properties.insert(
                    "justification".to_string(),
                    json!({
                        "type": "string",
                        "description": "User-facing reason for requiring approval."
                    }),
                );
                properties.insert(
                    "prefix_rule".to_string(),
                    json!({
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Command prefix to approve for the rest of this run, for example git pull."
                    }),
                );
                properties.insert(
                    "process_action".to_string(),
                    json!({
                        "type": "string",
                        "enum": ["list", "logs", "kill", "wait", "ready", "send", "kill_all"],
                        "description": "'list' | 'logs' | 'kill' | 'wait' | 'ready' | 'send' | 'kill_all' (command carries a session ID or background process name)."
                    }),
                );
            }
            if tool.name == "shell"
                && subagent_join_enabled()
                && let Some(properties) = spec
                    .pointer_mut("/function/parameters/properties")
                    .and_then(Value::as_object_mut)
            {
                properties.insert(
                    "persistent".to_string(),
                    json!({
                        "type": "boolean",
                        "description": ds_shell::PERSISTENT_MARKER_WORDING,
                    }),
                );
            }
            spec
        })
        .collect();
    let mut mcp_specs = mcp::tool_specs_for_scope(&scope);
    if let Some(servers) = &mcp_allowed {
        mcp_specs.retain(|spec| {
            let name = spec
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let server = name
                .trim_start_matches("mcp__")
                .split("__")
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            servers.contains(&server)
        });
    }
    if mcp_specs.len() > MCP_EAGER_LIMIT {
        mcp_specs.retain(|spec| {
            spec.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|name| active_mcp.contains(name))
        });
    }
    specs.extend(mcp_specs);
    specs.extend(dynamic_tool_specs(agent_allowed.as_ref()));
    specs.extend(override_specs(agent_allowed.as_ref(), false));
    let removed = removed_tool_names();
    let specs = dedupe_specs_last_wins(specs);
    if removed.is_empty() {
        specs
    } else {
        specs
            .into_iter()
            .filter(|spec| !removed.contains(spec_name(spec)))
            .collect()
    }
}

/// Program eligibility for built-ins and MCP tools. MCP servers opt out with
/// `"codemode": false`.
pub(crate) fn is_program_tool(name: &str) -> bool {
    if let Some(tool) = dynamic_tool(name) {
        return tool.codemode;
    }
    match tool_resolution(name) {
        ToolResolution::Active(chain) => {
            return chain.last().is_some_and(|(_, meta)| meta.codemode);
        }
        ToolResolution::Removed => return false,
        ToolResolution::None => {}
    }
    if name.starts_with("mcp__") {
        mcp::is_codemode_tool(name)
    } else {
        is_program(name)
    }
}

/// OpenCode tools that keep `codemode: false` in the base surface: core
/// shell/file/search work stays direct until `full_codemode` pins it.
fn is_codemode_catalog_tool(name: &str) -> bool {
    is_program_tool(name) && inventory::is_codemode(name)
}

/// Whether a tool is reachable only through `execute` for the active surface.
fn codemode_tool_is_catalog(name: &str, full: bool) -> bool {
    if full {
        is_program_tool(name)
    } else {
        is_codemode_catalog_tool(name)
    }
}

fn mcp_server_allowed(name: &str, mcp_servers: Option<&[String]>) -> bool {
    let Some(servers) = mcp_servers else {
        return true;
    };
    let server = name
        .trim_start_matches("mcp__")
        .split("__")
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    servers
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(&server))
}

fn spec_name(spec: &Value) -> &str {
    spec.get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// Dynamic plugin tools (Phase 11 JS host, `stark-js-host`).
//
// External JS plugins register tools through the host's
// `tool.transform((editor) => editor.add(...))`; the host converts each
// registration into a `DynamicToolDef` here. Dynamic tools join the
// advertised specs after the frozen contract + MCP surface and dispatch
// ahead of the contract checks (they are not in the frozen built-in tool
// contract — `backend-rs/specs/tool-specs.json` is unchanged).
// ---------------------------------------------------------------------------

/// Execution environment for one dynamic plugin tool call: the
/// cooperative cancellation token from `ToolContext.cancel` and the
/// progress sink wired to `ToolContext.code_delta` (emits a
/// `tool_progress` delta tagged with the tool name).
#[derive(Clone)]
pub struct DynamicCallEnv {
    pub cancel: tokio_util::sync::CancellationToken,
    pub progress: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

impl Default for DynamicCallEnv {
    fn default() -> Self {
        Self {
            cancel: tokio_util::sync::CancellationToken::new(),
            progress: None,
        }
    }
}

/// Handler future for a dynamic plugin tool: `(input, call_context, env)`
/// JSON in, upstream `Tool.Result` JSON out (or an error message).
pub type DynamicToolFuture = std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
pub type DynamicToolHandler =
    Arc<dyn Fn(Value, Value, DynamicCallEnv) -> DynamicToolFuture + Send + Sync>;
/// Hooks receive the full event object and return it (possibly
/// mutated in place by the JS hook); the host bridge always returns
/// the event object, mirroring upstream copying mutated
/// `tool`/`input`/`result`/`error` back after the hook runs.
pub type DynamicHookHandler = Arc<dyn Fn(Value) -> DynamicToolFuture + Send + Sync>;

/// Calls the original (pre-override) tool under the current call
/// context: `(name, input) -> Tool.Result-shaped JSON`
/// (`{content, metadata, is_error}`) or an error message.
pub type OverrideCall = Arc<dyn Fn(String, Value) -> DynamicToolFuture + Send + Sync>;
/// A plugin's replacement execute for an existing tool (upstream
/// `ToolEditor.update` on a foreign tool): receives the input, the
/// call-context JSON, the original-call capability, and the call env.
pub type OverrideHandler =
    Arc<dyn Fn(Value, Value, OverrideCall, DynamicCallEnv) -> DynamicToolFuture + Send + Sync>;

#[derive(Clone)]
pub struct DynamicToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub plugin_id: String,
    pub handler: DynamicToolHandler,
    /// Upstream `options.codemode !== false` (default program-callable).
    pub codemode: bool,
    /// Upstream `options.permission` action, when declared.
    pub permission: Option<String>,
    /// Declared JSON-Schema output (`tool.output`), when provided as a
    /// plain schema object.
    pub output_schema: Option<Value>,
    /// Upstream `options.namespace`: Code Mode catalog grouping.
    pub namespace: Option<String>,
}

/// Definition metadata from a foreign-tool `editor.update` draft
/// (upstream replaces the whole definition on commit).
#[derive(Clone)]
pub struct OverrideMeta {
    pub description: String,
    pub parameters: Value,
    pub codemode: bool,
    pub permission: Option<String>,
}

enum ToolOp {
    Override(OverrideHandler, OverrideMeta),
    Removed,
}

/// Resolution of the ordered editor ops for one tool name:
/// replaying ops in order (upstream single-Map semantics) yields
/// either no override, a terminal removal, or the wrapper chain
/// bottom-to-top.
enum ToolResolution {
    None,
    Removed,
    Active(Vec<(OverrideHandler, OverrideMeta)>),
}

struct DynamicState {
    tools: Vec<DynamicToolDef>,
    before_hooks: Vec<(String, DynamicHookHandler)>,
    after_hooks: Vec<(String, DynamicHookHandler)>,
    /// (tool name, plugin id, op) in registration order.
    ops: Vec<(String, String, ToolOp)>,
    /// (namespace name, description, plugin id) from
    /// `editor.namespace` registrations.
    namespaces: Vec<(String, String, String)>,
}

static DYNAMIC_STATE: Mutex<DynamicState> = Mutex::new(DynamicState {
    tools: Vec::new(),
    before_hooks: Vec::new(),
    after_hooks: Vec::new(),
    ops: Vec::new(),
    namespaces: Vec::new(),
});

fn resolve_tool_ops(state: &DynamicState, name: &str) -> ToolResolution {
    let mut chain: Vec<(OverrideHandler, OverrideMeta)> = Vec::new();
    for (existing, _, op) in &state.ops {
        if existing != name {
            continue;
        }
        match op {
            ToolOp::Removed => return ToolResolution::Removed,
            ToolOp::Override(handler, meta) => {
                chain.push((handler.clone(), meta.clone()));
            }
        }
    }
    if chain.is_empty() {
        ToolResolution::None
    } else {
        ToolResolution::Active(chain)
    }
}

/// Replaces all registrations for `plugin_id` (used on (re)load),
/// keeping the plugin's position in every list (upstream Map
/// position retention) and replacing same-named tools from other
/// plugins (latest registration wins in one registry).
pub fn register_plugin_tools(
    plugin_id: &str,
    tools: Vec<DynamicToolDef>,
    before_hooks: Vec<(String, DynamicHookHandler)>,
    after_hooks: Vec<(String, DynamicHookHandler)>,
) {
    fn splice_hooks(
        hooks: &mut Vec<(String, DynamicHookHandler)>,
        plugin_id: &str,
        new_hooks: Vec<(String, DynamicHookHandler)>,
    ) {
        let pos = hooks.iter().position(|(owner, _)| owner == plugin_id);
        hooks.retain(|(owner, _)| owner != plugin_id);
        let at = pos.unwrap_or(hooks.len()).min(hooks.len());
        for (offset, hook) in new_hooks.into_iter().enumerate() {
            hooks.insert(at + offset, (plugin_id.to_string(), hook.1));
        }
    }
    let mut state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let new_names: HashSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    let pos = state
        .tools
        .iter()
        .position(|tool| tool.plugin_id == plugin_id || new_names.contains(&tool.name));
    state
        .tools
        .retain(|tool| tool.plugin_id != plugin_id && !new_names.contains(&tool.name));
    let at = pos.unwrap_or(state.tools.len()).min(state.tools.len());
    for (offset, tool) in tools.into_iter().enumerate() {
        state.tools.insert(at + offset, tool);
    }
    splice_hooks(&mut state.before_hooks, plugin_id, before_hooks);
    splice_hooks(&mut state.after_hooks, plugin_id, after_hooks);
    state.ops.retain(|(_, owner, _)| owner != plugin_id);
    state.namespaces.retain(|(_, _, owner)| owner != plugin_id);
}

/// Registers a foreign-tool override (same-plugin re-registration
/// replaces its previous op in place). Ignored when the tool's
/// resolved state is Removed (upstream update on a missing entry
/// is a no-op in the single registry map).
pub fn register_tool_override(
    name: &str,
    plugin_id: &str,
    meta: OverrideMeta,
    handler: OverrideHandler,
) {
    let mut state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if matches!(resolve_tool_ops(&state, name), ToolResolution::Removed) {
        return;
    }
    state.ops.retain(|(existing, owner, op)| {
        !(existing == name && owner == plugin_id && matches!(op, ToolOp::Override(..)))
    });
    state.ops.push((
        name.to_string(),
        plugin_id.to_string(),
        ToolOp::Override(handler, meta),
    ));
}

/// Registers a foreign-tool removal (terminal in resolution).
pub fn register_removed_tool(name: &str, plugin_id: &str) {
    let mut state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state
        .ops
        .push((name.to_string(), plugin_id.to_string(), ToolOp::Removed));
}

fn tool_resolution(name: &str) -> ToolResolution {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    resolve_tool_ops(&state, name)
}

/// Registers a tool namespace description for the Code Mode
/// catalog (upstream `editor.namespace`). Invalid names (empty
/// or non-`[A-Za-z0-9_-]` dot segments) are logged and skipped,
/// mirroring upstream's RegistrationError path.
pub fn register_tool_namespace(name: &str, description: &str, plugin_id: &str) {
    let valid = !name.is_empty()
        && name.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        });
    if !valid {
        tracing::warn!(
            target: "stark_tools",
            "skipping invalid tool namespace registration: {name:?}"
        );
        return;
    }
    let mut state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Ownership stack: replace only the same plugin's entry so
    // unregistering an overwriting plugin resurfaces the earlier
    // registration (upstream Map + transform replay semantics).
    state
        .namespaces
        .retain(|(existing, _, owner)| !(existing == name && owner == plugin_id));
    state.namespaces.push((
        name.to_string(),
        description.to_string(),
        plugin_id.to_string(),
    ));
}

/// Plugin-registered namespace descriptions, merged over MCP
/// server namespace descriptions for the Code Mode catalog.
pub fn plugin_namespace_descriptions() -> HashMap<String, String> {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut descriptions: HashMap<String, String> = HashMap::new();
    for (name, description, _) in &state.namespaces {
        // Latest registration wins; empty descriptions register
        // the namespace without a catalog description.
        if description.is_empty() {
            descriptions.remove(name);
        } else {
            descriptions.insert(name.clone(), description.clone());
        }
    }
    descriptions
}

/// The Code Mode namespace a dynamic tool belongs to, if declared.
pub fn dynamic_tool_namespace(name: &str) -> Option<String> {
    DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .and_then(|tool| tool.namespace.clone())
}

/// The plugin that registered the dynamic tool `name`, if any.
pub fn dynamic_tool_plugin(name: &str) -> Option<String> {
    DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .map(|tool| tool.plugin_id.clone())
}

/// Specs from foreign-tool overrides (top-of-chain metadata),
/// honoring an agent allowlist and the codemode filter.
pub fn override_specs(allowed: Option<&HashSet<String>>, codemode_only: bool) -> Vec<Value> {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut names: Vec<&str> = Vec::new();
    for (name, _, op) in &state.ops {
        if matches!(op, ToolOp::Override(..)) && !names.contains(&name.as_str()) {
            names.push(name.as_str());
        }
    }
    let mut specs = Vec::new();
    for name in names {
        if allowed.is_some_and(|allowed| !allowed.contains(&name.to_ascii_lowercase())) {
            continue;
        }
        if let ToolResolution::Active(chain) = resolve_tool_ops(&state, name)
            && let Some((_, meta)) = chain.last()
            && (!codemode_only || meta.codemode)
        {
            specs.push(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": meta.description,
                    "parameters": meta.parameters,
                },
            }));
        }
    }
    specs
}

/// Names of tools removed by any plugin (hidden from specs).
pub fn removed_tool_names() -> HashSet<String> {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut names: Vec<&str> = Vec::new();
    for (name, _, _) in &state.ops {
        if !names.contains(&name.as_str()) {
            names.push(name.as_str());
        }
    }
    names
        .into_iter()
        .filter(|name| matches!(resolve_tool_ops(&state, name), ToolResolution::Removed))
        .map(str::to_string)
        .collect()
}

pub fn unregister_plugin_tools(plugin_id: &str) {
    register_plugin_tools(plugin_id, Vec::new(), Vec::new(), Vec::new());
}

fn dynamic_tool(name: &str) -> Option<DynamicToolDef> {
    DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .cloned()
}

fn dynamic_hooks(before: bool) -> Vec<DynamicHookHandler> {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if before {
        state
            .before_hooks
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect()
    } else {
        state
            .after_hooks
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect()
    }
}

/// Provider specs for registered plugin tools, honoring an explicit
/// agent allowlist when present. With `codemode_only`, only
/// program-callable tools (`options.codemode !== false`) appear.
pub fn dynamic_tool_specs(allowed: Option<&HashSet<String>>) -> Vec<Value> {
    dynamic_tool_specs_filtered(allowed, false)
}

pub fn dynamic_tool_specs_filtered(
    allowed: Option<&HashSet<String>>,
    codemode_only: bool,
) -> Vec<Value> {
    let state = DYNAMIC_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state
        .tools
        .iter()
        .filter(|tool| {
            allowed.is_none_or(|allowed| allowed.contains(&tool.name.to_ascii_lowercase()))
                && (!codemode_only || tool.codemode)
                && !matches!(
                    resolve_tool_ops(&state, &tool.name),
                    ToolResolution::Removed
                )
        })
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                },
            })
        })
        .collect()
}

/// Dedupes provider specs by tool name: later registrations win at
/// the first occurrence's position (upstream single-entry registry,
/// so a plugin tool named like a builtin replaces its spec).
fn dedupe_specs_last_wins(specs: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = Default::default();
    for spec in specs {
        let name = spec_name(&spec).to_string();
        if name.is_empty() {
            out.push(spec);
        } else if let Some(&at) = index.get(&name) {
            out[at] = spec;
        } else {
            index.insert(name, out.len());
            out.push(spec);
        }
    }
    out
}

fn hook_event(tool: &str, input: Value, ctx: &ToolContext) -> Value {
    json!({
        "tool": tool,
        "sessionID": ctx.chat_id,
        "agent": ctx.mode,
        "messageID": ctx.message_id.clone().unwrap_or_default(),
        "id": ctx.tool_call_id.clone().unwrap_or_default(),
        "codemode": ctx.in_program,
        "info": Value::Null,
        "input": input,
    })
}

/// Builds the dynamic-call execution environment from `ToolContext`:
/// cancellation follows `ctx.cancel`; progress maps onto a named
/// `tool_progress` delta when a delta sink is attached.
fn dynamic_call_env(ctx: &ToolContext, tool_name: &str) -> DynamicCallEnv {
    let progress = ctx.code_delta.as_ref().map(|emit| {
        let emit = emit.clone();
        let tool_name = tool_name.to_string();
        Arc::new(move |metadata: Value| {
            emit(stark_contract::Delta::tool_progress_for(
                tool_name.clone(),
                metadata,
            ));
        }) as Arc<dyn Fn(Value) + Send + Sync>
    });
    DynamicCallEnv {
        cancel: ctx.cancel.clone(),
        progress,
    }
}

/// Upstream `Tool.Context` base fields (without the JS-provided
/// `signal`/`progress`/`tool` members): `messageID` is the assistant
/// message id and `id` is the tool call id stamped on the dispatch
/// context.
fn dynamic_call_context(ctx: &ToolContext) -> Value {
    json!({
        "sessionID": ctx.chat_id,
        "agent": ctx.mode,
        "messageID": ctx.message_id.clone().unwrap_or_default(),
        "id": ctx.tool_call_id.clone().unwrap_or_default(),
        "codemode": ctx.in_program,
        "cwd": ctx.current_dir().to_string_lossy(),
        "workspaceID": ctx.workspace_id,
    })
}

/// Applies the `execute.before` chain to an event, returning the
/// (possibly renamed) tool name and (possibly mutated) input.
/// The bridge returns the full event object; hook return values
/// other than the event itself are ignored (upstream semantics).
#[allow(clippy::result_large_err)]
async fn run_before_hooks(
    name: &str,
    input: &mut Value,
    ctx: &ToolContext,
) -> Result<String, ToolOutcome> {
    let mut current = name.to_string();
    for hook in dynamic_hooks(true) {
        let event = hook_event(&current, input.clone(), ctx);
        match hook(event).await {
            Ok(returned) => {
                if let Some(new_input) = returned.get("input") {
                    *input = new_input.clone();
                }
                if let Some(renamed) = returned
                    .get("tool")
                    .and_then(Value::as_str)
                    .filter(|renamed| *renamed != current)
                {
                    current = renamed.to_string();
                }
            }
            Err(message) => return Err(ToolOutcome::err(message)),
        }
    }
    Ok(current)
}

/// Minimal declared-schema input validation for plugin tools
/// (object type, required fields, primitive property types, enums).
/// Full JSON Schema validation is out of scope for the JS host;
/// repairs for contract tools happen before this in `dispatch`.
fn validate_tool_input(args: &Value, schema: &Value) -> Option<String> {
    let schema = schema.as_object()?;
    if schema.get("type").and_then(Value::as_str) == Some("object") && !args.is_object() {
        return Some("Invalid arguments: expected an object".to_string());
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required.iter().filter_map(Value::as_str) {
            if args.get(field).is_none_or(Value::is_null) {
                return Some(format!("Invalid arguments: missing required \"{field}\""));
            }
        }
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object)
        && let Some(args) = args.as_object()
    {
        for (field, value) in args {
            let Some(property_schema) = properties.get(field).and_then(Value::as_object) else {
                continue;
            };
            if let Some(kind) = property_schema.get("type").and_then(Value::as_str)
                && !argument_matches(value, kind)
            {
                return Some(format!("Invalid arguments: \"{field}\" must be {kind}"));
            }
            if let Some(variants) = property_schema.get("enum").and_then(Value::as_array)
                && !variants.contains(value)
            {
                return Some(format!(
                    "Invalid arguments: \"{field}\" is not an allowed value"
                ));
            }
        }
    }
    None
}

fn output_string(result: &Value) -> String {
    match result.get("output") {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Maps an upstream `Tool.Result` to a `ToolOutcome` with upstream
/// precedence: string content, then non-empty content array, then
/// stringified output. Non-text content parts ride along as
/// children (Stark's structured-data channel).
fn outcome_from_result(result: &Value, output_schema: Option<&Value>) -> ToolOutcome {
    let mut children: Vec<Value> = Vec::new();
    let content = match result.get("content") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::Array(parts)) if !parts.is_empty() => {
            let mut text = String::new();
            for part in parts {
                match part {
                    Value::String(part) => text.push_str(part),
                    other => {
                        if let Some(part_text) = other["text"].as_str() {
                            text.push_str(part_text);
                        } else if other.get("type").is_some() {
                            children.push(other.clone());
                        }
                    }
                }
            }
            if text.is_empty() && children.is_empty() {
                output_string(result)
            } else {
                text
            }
        }
        _ => output_string(result),
    };
    if output_schema.is_some() && result.get("output").is_none() && result.get("content").is_none()
    {
        return ToolOutcome::err(
            "Plugin tool returned no output but declares an output schema".to_string(),
        );
    }
    let mut outcome = ToolOutcome::ok(content);
    outcome.children = children;
    if let Some(metadata) = result.get("metadata") {
        outcome = outcome.with_metadata(metadata.clone());
    }
    outcome
}

/// Runs one dynamic plugin tool call with its `execute.before` /
/// `execute.after` hooks (upstream `ToolHooks`): before-hooks may
/// mutate input or rename the tool; after-hooks may mutate the
/// settled result/error. Hook failures fail the call.
async fn dispatch_dynamic_tool(
    tool: &DynamicToolDef,
    name: &str,
    args: &Value,
    ctx: &ToolContext,
) -> ToolOutcome {
    let mut input = args.clone();
    let current_name = match run_before_hooks(name, &mut input, ctx).await {
        Ok(current) => current,
        Err(outcome) => return outcome,
    };
    let current = if current_name == name {
        tool.clone()
    } else {
        match dynamic_tool(&current_name) {
            Some(next) => next,
            None => {
                return ToolOutcome::err(format!(
                    "No tool named {current_name} currently available"
                ));
            }
        }
    };
    if let Some(action) = &current.permission
        && let Some(blocked) = crate::permissions::gate(
            ctx,
            action,
            std::slice::from_ref(&current_name),
            &current_name,
        )
        .await
    {
        return blocked;
    }
    if let Some(message) = validate_tool_input(&input, &current.parameters) {
        return ToolOutcome::err(message);
    }
    let call_context = dynamic_call_context(ctx);
    let env = dynamic_call_env(ctx, &current_name);
    let result_or_error = (current.handler)(input.clone(), call_context, env).await;
    let mut outcome = match &result_or_error {
        Ok(result) => outcome_from_result(result, current.output_schema.as_ref()),
        Err(message) => ToolOutcome::err(message.clone()),
    };
    for hook in dynamic_hooks(false) {
        let mut event = hook_event(&current_name, input.clone(), ctx);
        if outcome.is_error {
            event["status"] = json!("error");
            event["error"] = json!({"message": outcome.content});
        } else {
            event["status"] = json!("completed");
            if let Ok(result) = &result_or_error {
                event["result"] = result.clone();
            }
        }
        match hook(event).await {
            Ok(returned) => {
                if outcome.is_error {
                    if let Some(message) = returned["error"]["message"].as_str() {
                        outcome.content = message.to_string();
                    }
                } else if let Some(result) = returned.get("result").filter(|v| v.is_object()) {
                    outcome = outcome_from_result(result, current.output_schema.as_ref());
                }
            }
            Err(message) => return ToolOutcome::err(message),
        }
    }
    outcome
}

/// Replicates dispatch_inner's policy gates for the override
/// execution path (which never enters dispatch_inner for its own
/// work): agent allowlist, scope contract (contract tools only),
/// plan mode, read-only. Returns the blocked outcome when gated.
async fn enforce_override_gates(
    name: &str,
    args: &Value,
    ctx: &ToolContext,
) -> Option<ToolOutcome> {
    if !ctx.tool_allowed(name) {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "agent_tool_list", "scope": ctx.scope}),
        );
        return Some(ToolOutcome::err_class(
            ToolErrorClass::Blocked,
            format!(
                "[BLOCKED] Tool '{name}' is not enabled for this agent. Change the agent's tools config or continue without it."
            ),
        ));
    }
    if !name.starts_with("mcp__") && dynamic_tool(name).is_none() {
        let contract_scope = canonical_code_mode_scope(&ctx.scope).to_ascii_lowercase();
        if let Some(allowed) = contract().scope_map.get(&contract_scope)
            && !allowed.iter().any(|tool| tool == name)
            && contract().tool(name).is_some()
        {
            ctx.audit_event(
                "acl_denied",
                name,
                json!({"reason": "scope_contract", "scope": ctx.scope}),
            );
            return Some(ToolOutcome::err_class(
                ToolErrorClass::Blocked,
                format!(
                    "[BLOCKED] Tool '{name}' is not in the '{}' scope contract. Use one of: {}",
                    ctx.scope,
                    allowed.join(", ")
                ),
            ));
        }
    }
    if let Some(reason) = plan_mode_denial(&ctx.mode, name, args) {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "plan_mode", "scope": ctx.scope}),
        );
        return Some(ToolOutcome::err_class(ToolErrorClass::Blocked, reason));
    }
    if ctx.access == "read"
        && let Some(reason) = read_only_denial(name, args, ctx)
    {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "read_only", "scope": ctx.scope}),
        );
        return Some(ToolOutcome::err_class(ToolErrorClass::Blocked, reason));
    }
    None
}

/// Runs the full `dispatch()` pipeline for an original/nested
/// call on a blocking thread. The pipeline future is not `Send`
/// (deep reference captures across tool implementations), so the
/// future is created and driven inside `spawn_blocking` where
/// `block_on` polls it on that thread.
fn dispatch_via_blocking(
    tool_name: String,
    tool_input: Value,
    ctx: ToolContext,
) -> DynamicToolFuture {
    Box::pin(async move {
        match tokio::task::spawn_blocking(move || {
            let future = dispatch(&tool_name, &tool_input, &ctx);
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => handle.block_on(future),
                Err(_) => {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("throwaway runtime for nested dispatch");
                    runtime.block_on(future)
                }
            }
        })
        .await
        {
            Ok(outcome) => {
                if outcome.is_error {
                    Err(outcome.content)
                } else {
                    Ok(json!({
                        "content": outcome.content,
                        "metadata": outcome.metadata,
                    }))
                }
            }
            Err(error) => Err(format!("nested dispatch task failed: {error}")),
        }
    })
}

/// Executes an override chain (bottom-to-top registration order)
/// by iterative composition: each handler receives an
/// original-call capability invoking the chain below it,
/// bottoming out at a full `dispatch()` of the original tool
/// (hooks/repair/scrub included, override resolution skipped for
/// this name so it terminates). Calls to *other* tools route
/// through the full pipeline with their own resolution. The
/// permission gate applies the top-of-chain definition's action.
async fn dispatch_override_chain(
    name: &str,
    chain: Vec<(OverrideHandler, OverrideMeta)>,
    input: &Value,
    ctx: &ToolContext,
) -> ToolOutcome {
    let Some((_, top_meta)) = chain.last() else {
        return dispatch_inner(name, input, ctx).await;
    };
    if let Some(action) = &top_meta.permission {
        let resources = vec![name.to_string()];
        if let Some(blocked) = crate::permissions::gate(ctx, action, &resources, name).await {
            return blocked;
        }
    }
    let call_context = dynamic_call_context(ctx);
    let env = dynamic_call_env(ctx, name);
    // Bottom: the original tool via the full pipeline.
    let bottom_ctx = ctx
        .clone()
        .with_nested_call(true)
        .with_skip_tool_override(true);
    let mut current: OverrideCall = Arc::new(move |tool_name, tool_input| {
        let inner_ctx = bottom_ctx.clone();
        dispatch_via_blocking(tool_name, tool_input, inner_ctx)
    });
    let own_name = name.to_string();
    for (handler, _) in &chain {
        let below = current.clone();
        let handler = handler.clone();
        let call_context = call_context.clone();
        let env = env.clone();
        let own_name = own_name.clone();
        let ctx_clone = ctx.clone();
        current = Arc::new(move |tool_name, tool_input| {
            let below = below.clone();
            let handler = handler.clone();
            let call_context = call_context.clone();
            let env = env.clone();
            let own_name = own_name.clone();
            let ctx_clone = ctx_clone.clone();
            Box::pin(async move {
                if tool_name != own_name {
                    let inner_ctx = ctx_clone.clone().with_nested_call(true);
                    return dispatch_via_blocking(tool_name, tool_input, inner_ctx).await;
                }
                handler(tool_input, call_context, below, env).await
            })
        });
    }
    match current(name.to_string(), input.clone()).await {
        Ok(value) => outcome_from_result(&value, None),
        Err(message) => ToolOutcome::err(message),
    }
}

/// Wraps a built-in dispatch with plugin `execute.before`/`after`
/// hooks and foreign-tool overrides (upstream hooks wrap every
/// tool execution, including nested program calls). Nested
/// program calls of dynamic tools run their hooks inside
/// `dispatch_dynamic_tool`; the Code Mode repair path enters
/// `dispatch_inner` directly so hooks fire exactly once.
async fn dispatch_with_plugin_hooks(name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    let resolution0 = if ctx.skip_tool_override {
        ToolResolution::None
    } else {
        tool_resolution(name)
    };
    if matches!(resolution0, ToolResolution::Removed) {
        return ToolOutcome::err(format!("No tool named {name} currently available"));
    }
    let has_hooks = !dynamic_hooks(true).is_empty() || !dynamic_hooks(false).is_empty();
    if !has_hooks && matches!(resolution0, ToolResolution::None) {
        return dispatch_inner(name, args, ctx).await;
    }
    let is_dynamic_initial = dynamic_tool(name).is_some();
    let mut input = args.clone();
    let current = if is_dynamic_initial {
        name.to_string()
    } else {
        match run_before_hooks(name, &mut input, ctx).await {
            Ok(current) => current,
            Err(outcome) => return outcome,
        }
    };
    let resolution = if ctx.skip_tool_override {
        ToolResolution::None
    } else {
        tool_resolution(&current)
    };
    if matches!(resolution, ToolResolution::Removed) {
        return ToolOutcome::err(format!("No tool named {current} currently available"));
    }
    let mut outcome = match &resolution {
        ToolResolution::Active(chain) => {
            if let Some(blocked) = enforce_override_gates(&current, &input, ctx).await {
                return blocked;
            }
            dispatch_override_chain(&current, chain.clone(), &input, ctx).await
        }
        _ => dispatch_inner(&current, &input, ctx).await,
    };
    // Dynamic tools run their own hooks inside dispatch_dynamic_tool
    // (also when reached via an override's original call at the
    // bottom of the chain); wrapper hooks apply to builtins.
    if !is_dynamic_initial && dynamic_tool(&current).is_none() {
        for hook in dynamic_hooks(false) {
            let mut event = hook_event(&current, input.clone(), ctx);
            if outcome.is_error {
                event["status"] = json!("error");
                event["error"] = json!({"message": outcome.content});
            } else {
                event["status"] = json!("completed");
                event["result"] = json!({"content": outcome.content, "metadata": outcome.metadata});
            }
            match hook(event).await {
                Ok(returned) => {
                    if outcome.is_error {
                        if let Some(message) = returned["error"]["message"].as_str() {
                            outcome.content = message.to_string();
                        }
                    } else {
                        if let Some(content) = returned["result"]["content"].as_str() {
                            outcome.content = content.to_string();
                        }
                        let metadata = returned["result"]["metadata"].clone();
                        if !metadata.is_null() {
                            outcome.metadata = Some(metadata);
                        }
                    }
                }
                Err(message) => return ToolOutcome::err(message),
            }
        }
    }
    outcome
}

/// Direct provider surface. `Off` removes `execute`; `Only` hides every
/// program-capable tool so the model must use a program; `Hybrid` keeps core
/// tools direct and catalogs only the long tail.
pub fn tool_specs_for_run(
    mode: &str,
    scope: &str,
    access: &str,
    active_mcp: &HashSet<String>,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
) -> Vec<Value> {
    // Compatibility surface: the contract's scope map without applying an
    // agent-level Code Mode policy. Production callers use
    // `tool_specs_for_run_with_code_mode`.
    tool_specs_for_run_with_code_mode(
        mode,
        scope,
        access,
        active_mcp,
        allowed_tools,
        mcp_servers,
        Mode::PLAIN,
    )
}

pub fn tool_specs_for_run_with_code_mode(
    mode: &str,
    scope: &str,
    access: &str,
    active_mcp: &HashSet<String>,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    codemode: Mode,
) -> Vec<Value> {
    tool_specs_for_run_with_code_mode_full(
        mode,
        scope,
        access,
        active_mcp,
        allowed_tools,
        mcp_servers,
        codemode,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn tool_specs_for_run_with_code_mode_full(
    mode: &str,
    scope: &str,
    access: &str,
    active_mcp: &HashSet<String>,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    codemode: Mode,
) -> Vec<Value> {
    // OpenCode enables Code Mode only where `execute` is reachable
    // (`codeModeAvailable(policy)`). Without it, every tool (including
    // catalog tools) stays direct. Full mode additionally requires the
    // flag, already folded into `codemode` by the caller.
    let explicit_execute = allowed_tools.is_some_and(has_execute_tool);
    let partition = execute_available(scope, explicit_execute);
    let full = partition && codemode.full;
    let mut specs =
        visible_specs_for_run(mode, scope, access, active_mcp, allowed_tools, mcp_servers);
    if full {
        // OpenCode `fullCodeModeHidden`: programs search and fetch through
        // shell and the `fetch` global, so these only add noise.
        specs.retain(|spec| !matches!(spec_name(spec), "glob" | "grep" | "webfetch"));
    }
    if partition {
        if full {
            specs.retain(|spec| !is_program_tool(spec_name(spec)));
        } else {
            // Plain Code Mode: core tools stay direct; only the long-tail
            // catalog moves behind `execute`.
            specs.retain(|spec| !is_codemode_catalog_tool(spec_name(spec)));
        }
        specs.retain(|spec| spec_name(spec) != "execute");
        specs.push(codemode::execute_spec(&Mode { full, ..codemode }));
    } else {
        // No `execute` contract for this scope: every tool stays direct.
        specs.retain(|spec| spec_name(spec) != "execute");
    }
    // `structured_output` is never a stock spec: the core run loop shapes
    // it per child session from the Code Mode marker (upstream context
    // hook deletes/shapes the registered tool the same way).
    specs.retain(|spec| spec_name(spec) != "structured_output");
    // The shell description names the selected shell (upstream rebuilds it
    // whenever the selection changes); specs are rebuilt per run here.
    for spec in &mut specs {
        if spec_name(spec) == "shell"
            && let Some(function) = spec.get_mut("function")
        {
            function["description"] = json!(ds_shell::shell_description(false));
        }
    }
    // OpenCode appends the Code Mode tool last so the direct tool prefix stays
    // stable and the dispatcher is visually separate.
    if let Some(index) = specs.iter().position(|spec| spec_name(spec) == "execute") {
        let execute = specs.remove(index);
        specs.push(execute);
    }
    specs
}

/// Tools callable from inside a `execute` program. Uses the same scope,
/// access, plan, and agent-allowlist filters as the direct surface so the
/// advertised catalog and the dispatch gate can never disagree.
pub fn program_specs_for_run(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
) -> Vec<Value> {
    program_specs_for_run_full(mode, scope, access, allowed_tools, mcp_servers, false)
}

pub fn program_specs_for_run_full(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
) -> Vec<Value> {
    program_specs_for_run_full_with_model(
        mode,
        scope,
        access,
        allowed_tools,
        mcp_servers,
        full,
        None,
    )
}

/// Code Mode program specs projected to upstream names/schemas, with the
/// model policy's `patch` vs `edit`/`write` visibility applied when the
/// model id is known.
#[allow(clippy::too_many_arguments)]
pub fn program_specs_for_run_full_with_model(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
    model: Option<&str>,
) -> Vec<Value> {
    let mut specs: Vec<Value> = visible_specs_for_run(
        mode,
        scope,
        access,
        &HashSet::new(),
        allowed_tools,
        mcp_servers,
    )
    .into_iter()
    // OpenCode base Code Mode catalogs only the tools that opt in; core
    // tools stay direct unless `full_codemode` pins them.
    .filter(|spec| codemode_tool_is_catalog(spec_name(spec), full))
    .filter(|spec| !full || !matches!(spec_name(spec), "glob" | "grep" | "webfetch"))
    .collect();
    // Deferred MCP tools are hidden from the direct provider list, but Code
    // Mode keeps the whole Code Mode server catalog searchable. Read-only
    // agents cannot call MCP at all, so the catalog avoids advertising it.
    let mut mcp_specs = if access == "read" {
        Vec::new()
    } else {
        mcp::codemode_tool_specs_for_scope(scope)
    };
    mcp_specs.retain(|spec| mcp_server_allowed(spec_name(spec), mcp_servers));
    for spec in mcp_specs {
        if !specs
            .iter()
            .any(|existing| spec_name(existing) == spec_name(&spec))
        {
            specs.push(spec);
        }
    }
    // JS plugin tools are program-callable too (dispatch goes through
    // the same dynamic path).
    let dynamic_allowed: Option<HashSet<String>> = allowed_tools.map(|names| {
        names
            .iter()
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });
    for spec in dynamic_tool_specs_filtered(dynamic_allowed.as_ref(), true) {
        if let Some(existing) = specs
            .iter_mut()
            .find(|existing| spec_name(existing) == spec_name(&spec))
        {
            *existing = spec;
        } else {
            specs.push(spec);
        }
    }
    for spec in override_specs(dynamic_allowed.as_ref(), true) {
        if let Some(existing) = specs
            .iter_mut()
            .find(|existing| spec_name(existing) == spec_name(&spec))
        {
            *existing = spec;
        } else {
            specs.push(spec);
        }
    }
    // Upstream Code Mode overrides: projected names/schemas (dotted namespaces,
    // direct definitions as the Code Mode definition, plus full-mode overrides
    // for the core file/shell tools).
    for spec in &mut specs {
        if spec_name(spec) == "shell"
            && let Some(function) = spec.get_mut("function")
        {
            function["description"] = json!(ds_shell::shell_description(full));
        }
    }
    let options = stark_contract::model_tool::SurfaceOptions {
        wait_offered: codemode::wait_offered(),
        subagent_join: crate::subagent_join_enabled(),
        codemode_shell_timeout: stark_config::flags::enabled("codemode_shell_timeout"),
    };
    let specs = stark_contract::model_tool::project_program_specs(&specs, full, &options);
    stark_contract::model_tool::apply_model_visibility(specs, model)
}

/// Program catalog for a live tool context, honoring the agent allowlist and
/// MCP server allowlist.
pub fn program_specs_for_context(ctx: &ToolContext) -> Vec<Value> {
    let allowed: Option<Vec<String>> = ctx
        .allowed_tools
        .as_ref()
        .map(|names| names.iter().cloned().collect());
    let servers: Option<Vec<String>> = ctx
        .mcp_servers
        .as_ref()
        .map(|names| names.iter().cloned().collect());
    program_specs_for_run_full_with_model(
        &ctx.mode,
        &ctx.scope,
        &ctx.access,
        allowed.as_deref(),
        servers.as_deref(),
        ctx.codemode_full(),
        ctx.model.as_deref(),
    )
}

/// The Code Mode inventory for one run, for the `core/codemode` instruction
/// source. Instruction state owns baselines/updates/epochs; there is no
/// per-chat codemode file state.
#[allow(clippy::too_many_arguments)]
pub fn codemode_inventory(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
) -> Vec<CodeModeCatalogItem> {
    codemode_inventory_for_model(mode, scope, access, allowed_tools, mcp_servers, full, None)
}

#[allow(clippy::too_many_arguments)]
pub fn codemode_inventory_for_model(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
    model: Option<&str>,
) -> Vec<CodeModeCatalogItem> {
    let specs = program_specs_for_run_full_with_model(
        mode,
        scope,
        access,
        allowed_tools,
        mcp_servers,
        full,
        model,
    );
    codemode::catalog_for_specs(&specs, full)
}

/// Catalog text injected into the system prompt. Mirrors OpenCode v2's
/// `# Code Mode` section: direct tools are named only by exclusion, and the
/// complete list carries exact signatures. Signatures are rendered by the
/// OpenCode `tool-schema` port (`codemode::schema`), so prompt bytes match
/// the worker runtime's catalog.
pub fn render_code_mode_catalog(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
) -> String {
    render_code_mode_catalog_full(mode, scope, access, allowed_tools, mcp_servers, false)
}

pub fn render_code_mode_catalog_full(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
) -> String {
    render_code_mode_catalog_full_with_model(
        mode,
        scope,
        access,
        allowed_tools,
        mcp_servers,
        full,
        None,
    )
}

pub fn render_code_mode_catalog_full_with_model(
    mode: &str,
    scope: &str,
    access: &str,
    allowed_tools: Option<&[String]>,
    mcp_servers: Option<&[String]>,
    full: bool,
    model: Option<&str>,
) -> String {
    let specs = program_specs_for_run_full_with_model(
        mode,
        scope,
        access,
        allowed_tools,
        mcp_servers,
        full,
        model,
    );
    codemode::render_catalog_for_specs(&specs, full)
}

/// `tools.name(...)` / `tools.ns.name(...)` / `tools["odd-name"](...)`.
/// Dotted program paths render per OpenCode `toolExpression` (with the
/// `tools` prefix included).
pub fn code_mode_tool_expression(name: &str) -> String {
    codemode::schema::tool_expression(&codemode::to_program_name(name))
}

pub fn plan_mode_denial(mode: &str, name: &str, args: &Value) -> Option<String> {
    if mode != "plan" {
        return None;
    }
    if is_plan_write(name) {
        return Some(format!(
            "[BLOCKED] Plan mode is read-only. Type /build to leave plan mode. ({name} is a write-class tool.)"
        ));
    }
    if name == "run_command" || name == "bash" || name == "shell" {
        let process_action = args
            .get("process_action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let background = args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || args
                .get("run_in_background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if !process_action.is_empty() || background {
            return Some(
                "[BLOCKED] Plan mode is read-only. Type /build to leave plan mode. (background processes and process actions are blocked.)"
                    .to_string(),
            );
        }
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        if let Err(reason) = stark_policy::check_read_only(command) {
            return Some(format!(
                "[BLOCKED] Plan mode is read-only. Type /build to leave plan mode. ({name} with write/side-effect verbs is blocked: {reason})"
            ));
        }
    }
    if name == "job" {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        if action == "kill" {
            return Some(
                "[BLOCKED] Plan mode is read-only. Type /build to leave plan mode. (job kill is blocked.)"
                    .to_string(),
            );
        }
    }
    None
}

pub fn read_only_denial(name: &str, args: &Value, ctx: &ToolContext) -> Option<String> {
    if ctx.access != "read" {
        return None;
    }
    if is_read_blocked(name) {
        return Some(format!(
            "[BLOCKED] Read-only agent cannot call {name}. Report findings or a proposed patch instead."
        ));
    }
    match name {
        "run_command" | "bash" | "shell" => {
            let background = args
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || args
                    .get("run_in_background")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let process_action = args
                .get("process_action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if background || !process_action.is_empty() {
                return Some(
                    "[BLOCKED] Read-only agents may not start background jobs or manage processes. Use a foreground read-only command."
                        .to_string(),
                );
            }
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            if let Err(reason) = stark_policy::check_read_only(command) {
                Some(format!(
                    "[BLOCKED] Read-only agent cannot run mutating commands ({reason}). Use read/grep."
                ))
            } else {
                None
            }
        }
        "job" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "kill" => Some(
                    "[BLOCKED] Read-only agent cannot kill jobs. Report findings instead."
                        .to_string(),
                ),
                _ => None,
            }
        }
        "browser_act" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "navigate" | "extract" | "screenshot" | "read" | "a11y" | "close" | "" => None,
                "network" => {
                    let network_action = args
                        .get("network_action")
                        .and_then(Value::as_str)
                        .unwrap_or("requests");
                    match network_action {
                        "requests" | "request" => None,
                        _ => Some(format!(
                            "[BLOCKED] Read-only agent cannot use browser_act network_action '{network_action}'. Allowed: requests, request."
                        )),
                    }
                }
                _ => Some(format!(
                    "[BLOCKED] Read-only agent cannot use browser_act '{action}'. Allowed: navigate, extract, screenshot, read, a11y, network (requests/request), close."
                )),
            }
        }
        "agent" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "merge" | "discard" => Some(format!(
                    "[BLOCKED] Read-only agent cannot use agent action '{action}'."
                )),
                _ => None,
            }
        }
        "personal_os" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let read_action = matches!(
                action.as_str(),
                "overview"
                    | "money_list"
                    | "money_summary"
                    | "todo_list"
                    | "food_summary"
                    | "training_summary"
            );
            if !read_action {
                return Some(format!(
                    "[BLOCKED] Read-only agent cannot write personal data ('{action}'). Allowed reads: overview, money_list, money_summary, todo_list, food_summary, training_summary."
                ));
            }
            None
        }
        _ => None,
    }
}

fn argument_matches(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// OpenCode v2 behavior: a direct call to a Code Mode tool still runs —
/// the snapshot path executes the tool directly as a nested call, not via a
/// worker program — and the result carries a repair note so the next turn
/// uses `execute`. Inner timeline deltas are suppressed so the transcript
/// shows one tool row, not two. Direct execution also keeps batch
/// same-path serialization applied to the repaired call.
async fn repair_direct_program_call(name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    let expression = code_mode_tool_expression(name);
    let inner = ctx.clone().with_in_program(true).without_code_delta();
    // The outer dispatch already applied repair/alias handling and
    // plugin hooks for this call; entering dispatch_inner directly
    // keeps exactly one hook execution (inner timeline deltas are
    // suppressed on the cloned context).
    let outcome = dispatch_inner(name, args, &inner).await;
    let mut content = format!(
        "<tool-repair>\nThere is no \"{name}\" tool, so this ran inside execute as {expression}(input). Call it there next time.\n</tool-repair>\n\n"
    );
    content.push_str(&outcome.content);
    ToolOutcome { content, ..outcome }
}

/// Upstream env-secret `execute.after` hook: scrub secret values
/// (active + retired, all encoded variants) from tool content and
/// metadata. No-op unless the `env_secrets` flag is on.
async fn scrub_env_secrets(mut outcome: ToolOutcome, ctx: &ToolContext) -> ToolOutcome {
    if !stark_config::flags::enabled("env_secrets") {
        return outcome;
    }
    let Ok(store) = stark_store::env_secrets::cached_store(&ctx.harness_root).await else {
        // Fail closed: with the flag on, an unscubbable outcome must
        // not reach the model (upstream defect propagation).
        outcome.content = "[REDACTED:secret store unavailable]".to_string();
        outcome.metadata = None;
        return outcome;
    };
    let Ok(redactor) = store
        .env_secret_redactor(&ctx.harness_root, &ctx.workspace_id)
        .await
    else {
        outcome.content = "[REDACTED:secret store unavailable]".to_string();
        outcome.metadata = None;
        return outcome;
    };
    if !redactor.active() {
        return outcome;
    }
    outcome.content = redactor.text(&outcome.content);
    if let Some(metadata) = &outcome.metadata {
        outcome.metadata = Some(redactor.value(metadata));
    }
    outcome
}

pub async fn dispatch(name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    // Provider-facing calls carry upstream effective names and argument
    // keys (`question`, `patch` + `patchText`, `edit` + camelCase, …).
    // Normalize them to Stark's internal dispatch keys before any gate.
    let (internal, internal_args) = stark_contract::model_tool::internalize_call(name, args);
    let name = internal.as_str();
    let args = &internal_args;
    // Tool-input repair (upstream `opencode.tool.input.repair`):
    // alias foreign tool names when the target exists and the called
    // name does not, repair the input against the tool schema, and
    // prepend the upstream `<tool-repair>` note so the model learns
    // the real name. `execute` itself is never repaired (its inner
    // calls repair normally through this same dispatch).
    let aliased = tool_repair::TOOL_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, target)| *target)
        // Raw list check: `contract().tool("bash")` itself falls back
        // to shell, which would hide the alias.
        .filter(|target| {
            contract().tools.iter().any(|tool| tool.name == *target)
                && !contract().tools.iter().any(|tool| tool.name == name)
        });
    let effective = aliased.unwrap_or(name);
    let mut repaired = args.clone();
    if effective != "execute" {
        if let Some(spec) = contract().tool(effective) {
            repaired = tool_repair::repair_tool_input(&repaired, &spec.parameters);
        }
        if effective == "shell" {
            repaired = tool_repair::rename_shell_cwd(&repaired);
        }
    }
    let dynamic_with_override = dynamic_tool(effective).is_some()
        && !ctx.skip_tool_override
        && !matches!(tool_resolution(effective), ToolResolution::None);
    let outcome = if effective == "execute"
        || (dynamic_tool(effective).is_some() && !dynamic_with_override)
    {
        dispatch_inner(effective, &repaired, ctx).await
    } else {
        dispatch_with_plugin_hooks(effective, &repaired, ctx).await
    };
    if let Some(target) = aliased {
        let note = if ctx.in_program {
            format!(
                "<tool-repair>\nThere is no \"{name}\" tool, so this ran inside execute as {}(input). Call it there next time.\n</tool-repair>\n\n",
                code_mode_tool_expression(target)
            )
        } else {
            format!(
                "<tool-repair>\nThere is no \"{name}\" tool, so this ran as \"{target}\". Call \"{target}\" next time.\n</tool-repair>\n\n"
            )
        };
        return scrub_env_secrets(
            ToolOutcome {
                content: format!("{note}{}", outcome.content),
                ..outcome
            },
            ctx,
        )
        .await;
    }
    scrub_env_secrets(outcome, ctx).await
}

async fn dispatch_inner(name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    // `bash` is the pre-shell name; old prompts/configs keep working.
    let name = if name == "bash" { "shell" } else { name };
    // `structured_output` is handled by the core run loop for direct calls
    // (it needs the session marker); reaching program dispatch means a
    // Code Mode script tried to call it (upstream codemode-agents text).
    if name == "structured_output" {
        return ToolOutcome::err("structured_output must be called directly, not inside execute.");
    }
    // Removed tools answer with their replacement first: a legacy name is not
    // a scope problem, and telling the model to "use a listed tool" hides the
    // exact rename it needs. This must precede the allowlist check, or
    // allowlisted agents (which exclude legacy names) never see the hint.
    const LEGACY_REPLACEMENTS: &[(&str, &str)] = &[
        ("read_file", "read"),
        ("edit_file", "edit"),
        ("search_code", "grep"),
        ("run_command", "shell"),
        ("ask_user", "ask_user_question"),
        ("call_subagent", "spawn_agent"),
        ("todo_write", "todowrite"),
        ("update_plan", "todowrite"),
    ];
    if let Some((legacy, replacement)) = LEGACY_REPLACEMENTS
        .iter()
        .find(|(legacy, _)| *legacy == name)
    {
        return ToolOutcome::err_class(
            ToolErrorClass::Unknown,
            format!("[BLOCKED] Tool '{legacy}' was removed. Use '{replacement}' instead."),
        );
    }
    // JS plugin tools (Phase 11 host) are not in the frozen contract;
    // they remain subject to the agent allowlist, scope-exempt only
    // from the contract check below, and dispatch after the
    // plan/read-only/codemode gates (see the dynamic dispatch site).
    let is_dynamic_tool = dynamic_tool(name).is_some();
    if !ctx.tool_allowed(name) {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "agent_tool_list", "scope": ctx.scope}),
        );
        return ToolOutcome::err_class(
            ToolErrorClass::Blocked,
            format!(
                "[BLOCKED] Tool '{name}' is not enabled for this agent. Change the agent's tools config or continue without it."
            ),
        );
    }
    // Enforce the frozen scope contract at dispatch, not only when
    // advertising. Without this a hallucinated legacy name (read_file,
    // run_command, ...) skipped the v2 permission gates.
    if !name.starts_with("mcp__") && !is_dynamic_tool {
        let contract_scope = canonical_code_mode_scope(&ctx.scope).to_ascii_lowercase();
        if let Some(allowed) = contract().scope_map.get(&contract_scope) {
            if !allowed.iter().any(|tool| tool == name) {
                // A name that is not in the frozen contract at all is a
                // hallucination, not a policy denial: say so, and list what
                // exists.
                if contract().tool(name).is_none() {
                    ctx.audit_event(
                        "acl_denied",
                        name,
                        json!({"reason": "unknown_tool", "scope": ctx.scope}),
                    );
                    return ToolOutcome::err_class(
                        ToolErrorClass::Unknown,
                        format!(
                            "Error: tool '{name}' does not exist in this harness. Use tool_search to find MCP tools, or one of: {}",
                            allowed.join(", ")
                        ),
                    );
                }
                ctx.audit_event(
                    "acl_denied",
                    name,
                    json!({"reason": "scope_contract", "scope": ctx.scope}),
                );
                return ToolOutcome::err_class(
                    ToolErrorClass::Blocked,
                    format!(
                        "[BLOCKED] Tool '{name}' is not in the '{}' scope contract. Use one of: {}",
                        ctx.scope,
                        allowed.join(", ")
                    ),
                );
            }
        } else if ctx.scope != "agent" && ctx.allowed_tools.is_none() {
            // Custom agents have no frozen scope entry. Without an explicit
            // closed ACL they must fail closed, not fall through to every
            // built-in tool.
            return ToolOutcome::err_class(
                ToolErrorClass::Blocked,
                format!(
                    "[BLOCKED] Agent scope '{}' has no tool contract. Refusing to run '{name}'.",
                    ctx.scope
                ),
            );
        }
    }
    if ctx.depth > 0 && matches!(name, "ask_user_question" | "ask_user") {
        return ToolOutcome::err_class(
            ToolErrorClass::Blocked,
            "[BLOCKED] Subagents run non-interactively: the user cannot answer here. Do not ask questions. Decide with the information you have, or report the decision/blocker to your parent in your final message.",
        );
    }
    if let Some(tool) = contract().tool(name)
        && let Some(required) = tool.required.iter().find(|required| {
            args.get(required.as_str())
                .is_none_or(serde_json::Value::is_null)
        })
    {
        let schema = tool.parameters.pointer(&format!("/properties/{required}"));
        let kind = schema
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("value");
        let hint = schema
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let received = args
            .get(required.as_str())
            .map(Value::to_string)
            .unwrap_or_else(|| "nothing".to_string());
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            format!(
                "Error: {name} requires '{required}' ({kind}). Got: {received}. {hint} Retry with corrected arguments."
            ),
        );
    }
    if let Some(tool) = contract().tool(name) {
        for required in &tool.required {
            let Some(value) = args.get(required.as_str()) else {
                continue;
            };
            let Some(kind) = tool
                .parameters
                .pointer(&format!("/properties/{required}/type"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if !argument_matches(value, kind) {
                return ToolOutcome::err_class(
                    ToolErrorClass::Args,
                    format!(
                        "Error: {name}.{required} must be {kind}, got {}. Retry with corrected arguments.",
                        value
                    ),
                );
            }
        }
    }
    if let Some(reason) = plan_mode_denial(&ctx.mode, name, args) {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "plan_mode", "scope": ctx.scope}),
        );
        return ToolOutcome::err_class(ToolErrorClass::Blocked, reason);
    }
    if ctx.access == "read"
        && let Some(reason) = read_only_denial(name, args, ctx)
    {
        ctx.audit_event(
            "acl_denied",
            name,
            json!({"reason": "read_only", "scope": ctx.scope}),
        );
        return ToolOutcome::err_class(ToolErrorClass::Blocked, reason);
    }
    if name == "execute" {
        if ctx.in_program {
            return ToolOutcome::err_class(
                ToolErrorClass::Blocked,
                "execute cannot be called from inside execute. Return a value instead.",
            );
        }
        if !ctx.codemode_available {
            ctx.audit_event(
                "acl_denied",
                name,
                json!({"reason": "code_mode_disabled", "scope": ctx.scope}),
            );
            return ToolOutcome::err_class(
                ToolErrorClass::Blocked,
                "[BLOCKED] Code Mode is disabled for this agent. Call tools directly.",
            );
        }
        return codemode::handle(ctx, args).await;
    }
    // Code Mode partition. Nested calls may only reach program-capable
    // built-ins; direct calls to those tools in `Only` mode are repaired into
    // a one-call program so the model gets the result and a nudge instead of
    // a dead end.
    if !ctx.nested_call && ctx.in_program && !codemode_tool_is_catalog(name, ctx.codemode_full()) {
        return ToolOutcome::err_class(
            ToolErrorClass::Blocked,
            format!("{name} cannot be called from inside execute. Call it directly instead."),
        );
    }
    if !ctx.nested_call
        && !ctx.in_program
        && ctx.codemode_available
        && codemode_tool_is_catalog(name, ctx.codemode_full())
    {
        return Box::pin(repair_direct_program_call(name, args, ctx)).await;
    }
    if let Some(tool) = dynamic_tool(name) {
        return dispatch_dynamic_tool(&tool, name, args, ctx).await;
    }
    if name.starts_with("mcp__") {
        if ctx.access == "read" {
            ctx.audit_event(
                "acl_denied",
                name,
                json!({"reason": "read_only_mcp", "scope": ctx.scope}),
            );
            return ToolOutcome::err_class(
                ToolErrorClass::Blocked,
                "[BLOCKED] Read-only agent cannot call MCP tools. Report findings instead.",
            );
        }
        return cancelable(ctx, name, mcp::call(name, args, ctx)).await;
    }
    match name {
        "shell" => ds_shell::shell(ctx, args).await,
        "job" => ds_shell::job(ctx, args).await,
        "read" => ds_fs::read(ctx, args).await,
        "apply_patch" => match args
            .get("input")
            .or_else(|| args.get("patch"))
            .and_then(Value::as_str)
        {
            Some(patch) if !patch.trim().is_empty() => crate::patch::apply_patch(ctx, patch).await,
            _ => ToolOutcome::err_class(
                ToolErrorClass::Args,
                "Error: apply_patch requires a non-empty 'patch' string",
            ),
        },
        "edit" => ds_fs::edit(ctx, args).await,
        "write" => ds_fs::write(ctx, args).await,
        "glob" => ds_fs::glob(ctx, args).await,
        "grep" => ds_fs::grep(ctx, args).await,
        "webfetch" => cancelable(ctx, "webfetch", webfetch::webfetch(ctx, args)).await,
        "ask_user_question" => ds_session::ask_user_question(ctx, args).await,
        "skill" => skills::skill(ctx, args).await,
        "tool_search" => mcp::search_tools(ctx, args).await,
        "todowrite" => todowrite(ctx, args).await,
        "opencode.models" => opencode_tools::models(ctx, args).await,
        "opencode.session.rename" => opencode_tools::session_rename(ctx, args).await,
        "opencode.session.move" => opencode_tools::session_move(ctx, args).await,
        "opencode.session.search" => opencode_tools::session_search(ctx, args).await,
        "opencode.session.read" => opencode_tools::session_read(ctx, args).await,
        "opencode.session.create" => opencode_tools::session_create(ctx, args).await,
        "opencode.session.prompt" => opencode_tools::session_prompt(ctx, args).await,
        "opencode.session.interrupt" => opencode_tools::session_interrupt(ctx, args).await,
        "cancel" => opencode_tools::cancel_tool(ctx, args).await,
        "wait" => opencode_tools::wait_tool(ctx, args).await,
        "opencode.worktree_create" => opencode_tools::worktree_create(ctx, args).await,
        "opencode.worktree_list" => opencode_tools::worktree_list(ctx, args).await,
        "opencode.worktree_remove" => opencode_tools::worktree_remove(ctx, args).await,
        "opencode.list_mcp_resources" => mcp::list_mcp_resources(ctx, args).await,
        "opencode.read_mcp_resource" => mcp::read_mcp_resource(ctx, args).await,
        "opencode.list_mcp_events" | "list_mcp_events" => {
            let server_name = args
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if server_name.is_empty() {
                ToolOutcome::err_class(
                    ToolErrorClass::Args,
                    "Error: list_mcp_events requires server",
                )
            } else if let Some(manager) = crate::McpManager::global() {
                match crate::mcp_events::list_mcp_events_output(&manager, &server_name).await {
                    Ok(output) => ToolOutcome::ok(output.to_string()).with_metadata(output),
                    Err(message) => ToolOutcome::err(message),
                }
            } else {
                ToolOutcome::err(format!(
                    "MCP server \"{server_name}\" is not connected or sends no events"
                ))
            }
        }
        "artifact_create" => artifacts::artifact_create(ctx, args).await,
        "artifact_read" => artifacts::artifact_read(ctx, args).await,
        "artifact_update" => artifacts::artifact_update(ctx, args).await,
        "artifact_delete" => artifacts::artifact_delete(ctx, args).await,
        "browser_act" => cancelable(ctx, "browser_act", browser::browser_act(ctx, args)).await,
        "dfd_bridge" => dfd::dfd_bridge(ctx, args).await,
        "create_client" => dfd::create_client(ctx, args).await,
        "files_changed" => changes::files_changed(ctx, args).await,
        "look_at_screen" => screen::look_at_screen(ctx, args).await,
        "set_screen_share" => screen::set_screen_share(ctx, args).await,
        "read_pdf" => docs::read_pdf(ctx, args).await,
        "create_docx" => docs::create_docx(ctx, args).await,
        "create_xlsx" => docs::create_xlsx(ctx, args).await,
        "personal_os" => personal::personal_os(ctx, args).await,
        other => ToolOutcome::err_class(
            ToolErrorClass::Unknown,
            format!("Error: tool '{other}' is not implemented by this backend"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(workspace: &std::path::Path) -> ToolContext {
        ToolContext::new(workspace, "test-chat", Arc::new(QuestionBroker::new()))
    }

    fn tool_names(specs: &[Value]) -> Vec<&str> {
        specs
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect()
    }

    #[tokio::test]
    async fn dispatch_failures_carry_a_typed_class() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).with_scope("developer");

        // Unknown tool name.
        let unknown = dispatch("no_such_tool", &json!({}), &ctx).await;
        assert_eq!(
            unknown.class,
            Some(ToolErrorClass::Unknown),
            "{}",
            unknown.content
        );

        // Removed legacy name.
        let legacy = dispatch("run_command", &json!({"command": "ls"}), &ctx).await;
        assert_eq!(
            legacy.class,
            Some(ToolErrorClass::Unknown),
            "{}",
            legacy.content
        );

        // Missing required argument.
        let missing = dispatch("read", &json!({}), &ctx).await;
        assert_eq!(
            missing.class,
            Some(ToolErrorClass::Args),
            "{}",
            missing.content
        );

        // Scope denial.
        let house = context(dir.path()).with_scope("house");
        let blocked = dispatch("apply_patch", &json!({"input": "*** Begin Patch"}), &house).await;
        assert!(
            blocked.class.is_some(),
            "denials must be typed: {}",
            blocked.content
        );
        // Legacy names get the rename hint even when the agent's
        // allowlist excludes them (hint precedes the allowlist check).
        let legacy = dispatch("run_command", &json!({"command": "echo hi"}), &house).await;
        assert!(legacy.is_error, "{}", legacy.content);
        assert!(
            legacy.content.contains("was removed. Use 'shell' instead"),
            "{}",
            legacy.content
        );
    }

    #[tokio::test]
    async fn cancelled_token_short_circuits_cancel_safe_tools() {
        use tokio_util::sync::CancellationToken;

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = context(dir.path()).with_cancel(cancel);
        // Cancel-safe tools return without spawning when already cancelled.
        let cancelled = dispatch("browser_act", &json!({"action": "extract"}), &ctx).await;
        assert!(cancelled.is_error, "{}", cancelled.content);
        assert_eq!(cancelled.class, Some(ToolErrorClass::Cancelled));
        // File reads are deliberately not wrapped: Stop must never leave a
        // half-written file, and reads complete normally.
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let read = dispatch("read", &json!({"file_path": "a.txt"}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("hello"), "{}", read.content);
    }

    #[test]
    fn every_error_class_has_actionable_guidance() {
        for class in [
            ToolErrorClass::Args,
            ToolErrorClass::Unknown,
            ToolErrorClass::Blocked,
            ToolErrorClass::Timeout,
            ToolErrorClass::Transport,
            ToolErrorClass::Exec,
            ToolErrorClass::Tool,
            ToolErrorClass::Cancelled,
        ] {
            let hint = class.hint();
            assert!(hint.len() > 40, "{class:?} hint too thin: {hint}");
            assert!(hint.ends_with('.'), "{class:?} hint not a sentence: {hint}");
        }
    }

    #[test]
    fn agent_allowlists_gate_advertised_tools_and_dispatch() {
        let ctx =
            context(std::path::Path::new(".")).with_allowed_tools(Some(vec!["read".to_string()]));
        assert!(ctx.tool_allowed("read"));
        assert!(!ctx.tool_allowed("bash"));
        assert!(ctx.tool_allowed("mcp__github__create_issue"));

        let ctx = context(std::path::Path::new("."))
            .with_allowed_tools(Some(vec!["read".to_string()]))
            .with_mcp_servers(Some(vec!["github".to_string()]));
        assert!(ctx.tool_allowed("read"));
        assert!(!ctx.tool_allowed("bash"));
        assert!(ctx.tool_allowed("mcp__github__create_issue"));
        assert!(!ctx.tool_allowed("mcp__sentry__list_issues"));

        let specs = tool_specs_for_run(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            Some(&["read".to_string()]),
            Some(&[]),
        );
        let names = tool_names(&specs);
        assert_eq!(names, vec!["read", "execute"]);
    }

    #[test]
    fn join_flag_exposes_persistent_shell_marker_and_cleanup_wording() {
        let _flags = crate::set_subagent_join_flag_for_test(true);
        let specs = tool_specs_for_scope("developer", "developer");
        let shell = specs
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .expect("shell spec");
        assert!(
            shell["function"]["description"]
                .as_str()
                .unwrap()
                .contains(ds_shell::PERSISTENT_CLEANUP_WORDING)
        );
        assert_eq!(
            shell["function"]["parameters"]["properties"]["persistent"]["description"],
            json!(ds_shell::PERSISTENT_MARKER_WORDING)
        );
        let catalog =
            render_code_mode_catalog_full("build", "developer", "write", None, None, true);
        assert!(catalog.contains("persistent?:"), "{catalog}");
        assert!(
            catalog.contains(ds_shell::PERSISTENT_MARKER_WORDING),
            "{catalog}"
        );
        assert!(
            catalog.contains(ds_shell::PERSISTENT_CLEANUP_WORDING),
            "{catalog}"
        );
        let program = program_specs_for_run_full("build", "developer", "write", None, None, true);
        let shell = program
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .expect("codemode shell spec");
        assert!(
            shell["function"]["parameters"]["properties"]
                .get("persistent")
                .is_some()
        );
        assert!(
            shell["function"]["parameters"]["properties"]
                .get("background")
                .is_none()
        );
        if stark_config::flags::enabled("codemode_shell_timeout") {
            assert_eq!(
                shell["function"]["parameters"]["properties"]["timeout"]["description"],
                json!(
                    "Stops the command and throws after this many milliseconds (default 600000, max 7200000)."
                )
            );
        } else {
            assert!(
                shell["function"]["parameters"]["properties"]
                    .get("timeout")
                    .is_none()
            );
        }
    }

    #[test]
    fn join_off_keeps_shell_without_persistent_marker() {
        let _flags = crate::set_subagent_join_flag_for_test(false);
        let specs = tool_specs_for_scope("developer", "developer");
        let shell = specs
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .expect("shell spec");
        assert!(
            shell["function"]["parameters"]["properties"]
                .get("persistent")
                .is_none()
        );
        assert!(
            !shell["function"]["description"]
                .as_str()
                .unwrap()
                .contains(ds_shell::PERSISTENT_CLEANUP_WORDING)
        );
    }

    #[test]
    fn tool_specs_exposes_shell_fields() {
        let specs = tool_specs();
        let shell = specs
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .expect("shell spec");
        let properties = shell
            .pointer("/function/parameters/properties")
            .expect("shell properties");
        assert!(properties.get("workdir").is_some());
        assert!(properties.get("timeout").is_some());
        assert!(properties.get("background").is_some());
        assert!(tool_names(&specs).contains(&"todowrite"));
    }

    #[test]
    fn plan_mode_hides_write_tools_and_guards_shell() {
        let build = tool_specs_for_scope("build", "developer");
        let plan = tool_specs_for_scope("plan", "developer");
        assert!(tool_names(&build).contains(&"edit"));
        assert!(tool_names(&build).contains(&"spawn_agent"));
        // V2 coding catalogs stay stable across plan/build; dispatch carries
        // the plan guard instead of hiding the tools.
        assert!(tool_names(&plan).contains(&"edit"));
        assert!(tool_names(&plan).contains(&"spawn_agent"));
        assert!(tool_names(&plan).contains(&"execute"));
        assert!(!tool_names(&plan).contains(&"agent"));
        assert!(tool_names(&plan).contains(&"todowrite"));
        assert!(tool_names(&plan).contains(&"shell"));

        // Legacy scopes keep the old plan filter.
        let legacy_plan = tool_specs_for_scope("plan", "agent");
        assert!(!tool_names(&legacy_plan).contains(&"edit"));
        assert!(!tool_names(&legacy_plan).contains(&"spawn_agent"));

        assert!(
            plan_mode_denial(
                "plan",
                "edit",
                &json!({"file_path": "a.txt", "new_string": "x"})
            )
            .is_some()
        );
        assert!(plan_mode_denial("plan", "bash", &json!({"command": "ls"})).is_none());
        assert!(
            plan_mode_denial("plan", "bash", &json!({"command": "echo x > out.txt"})).is_some()
        );
        assert!(plan_mode_denial("build", "edit", &json!({})).is_none());
        // `execute` is a dispatcher; its inner calls carry the plan guard.
        assert!(plan_mode_denial("plan", "execute", &json!({"code": "return 1"})).is_none());
        assert!(plan_mode_denial("plan", "agent", &json!({"action": "spawn"})).is_some());
    }

    #[test]
    fn scope_limits_tools_to_agent_acl() {
        let developer = tool_specs_for_scope("build", "developer");
        let names = tool_names(&developer);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"apply_patch"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"spawn_agent"));
        assert!(names.contains(&"todowrite"));
        assert!(names.contains(&"webfetch"));
        assert!(!names.contains(&"web_fetch"));
        assert!(!names.contains(&"web_search"));
        assert!(!names.contains(&"read_file"));
        assert!(!names.contains(&"read_pdf"));

        let general = tool_specs_for_scope("build", "general");
        let names = tool_names(&general);
        assert_eq!(names.len(), 41);
        assert!(names.contains(&"spawn_agent"));
        assert!(names.contains(&"shell"));
        assert!(names.contains(&"read"));
        assert!(names.contains(&"glob"));
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"todowrite"));
        assert!(names.contains(&"read_pdf"));
        assert!(names.contains(&"create_docx"));
        assert!(names.contains(&"look_at_screen"));
        assert!(names.contains(&"set_screen_share"));
        assert!(names.contains(&"personal_os"));
        assert!(names.contains(&"cancel"));
        assert!(names.contains(&"opencode.list_mcp_events"));
        assert!(!names.contains(&"edit_file"));
        assert!(!names.contains(&"read_file"));
        assert!(!names.contains(&"run_command"));

        let dfd = tool_specs_for_scope("build", "dfd");
        let names = tool_names(&dfd);
        assert_eq!(names.len(), 32);
        assert!(names.contains(&"spawn_agent"));
        assert!(names.contains(&"workspace"));
        assert!(names.contains(&"dfd_bridge"));
        assert!(names.contains(&"create_client"));
        assert!(names.contains(&"files_changed"));
        assert!(names.contains(&"shell"));
        assert!(!names.contains(&"run_command"));

        let house = tool_specs_for_scope("build", "house");
        let names = tool_names(&house);
        assert_eq!(names.len(), 30);
        assert!(names.contains(&"spawn_agent"));
        assert!(names.contains(&"personal_os"));
        assert!(names.contains(&"shell"));
        assert!(!names.contains(&"run_command"));

        let orchestrator = tool_specs_for_scope("build", "orchestrator");
        let names = tool_names(&orchestrator);
        assert_eq!(names.len(), 38);
        assert!(names.contains(&"canvas_mode"));
        assert!(names.contains(&"schedule"));
        assert!(names.contains(&"create_group"));
        assert!(names.contains(&"group_board"));
        assert!(names.contains(&"group_item_detail"));
        assert!(names.contains(&"group_events"));
        assert!(names.contains(&"group_update"));
        assert!(names.contains(&"workspace"));
        assert!(names.contains(&"delegate"));
        assert!(names.contains(&"delegation_status"));
        assert!(names.contains(&"job_message"));
        assert!(names.contains(&"job_cancel"));
        assert!(names.contains(&"give_note"));
        // The manager inspects only through read-only bash and coordinates.
        for tool in ["shell", "ask_user_question"] {
            assert!(names.contains(&tool), "orchestrator missing {tool}");
        }
        assert!(!names.contains(&"ask_user"));
        assert!(!names.contains(&"agent"));
        assert_eq!(
            tool_names(&tool_specs_for_scope("build", "agent")).len(),
            64
        );
    }

    #[test]
    fn developer_scope_keeps_code_mode_in_plan_mode() {
        let developer_specs = tool_specs_for_scope("build", "developer");
        let developer: std::collections::BTreeSet<&str> =
            tool_names(&developer_specs).into_iter().collect();
        assert_eq!(developer.len(), 19);
        assert!(developer.contains("execute"));
        // Plan mode keeps the catalog stable for the coding surface.
        let plan_specs = tool_specs_for_scope("plan", "developer");
        let plan = tool_names(&plan_specs);
        assert!(plan.contains(&"execute"));
    }

    #[tokio::test]
    async fn personal_os_dispatch_follows_scope_and_access() {
        let dir = tempfile::tempdir().unwrap();

        let general = context(dir.path()).with_scope("general");
        let added = dispatch(
            "personal_os",
            &json!({"action": "todo_add", "text": "Water plants"}),
            &general,
        )
        .await;
        assert!(!added.is_error, "{}", added.content);
        let overview = dispatch("personal_os", &json!({"action": "overview"}), &general).await;
        assert!(!overview.is_error, "{}", overview.content);
        assert!(overview.content.contains("1 open"), "{}", overview.content);

        // House is read-only: personal_os reads work, writes blocked.
        let house = context(dir.path()).with_scope("house").with_access("read");
        let read = dispatch("personal_os", &json!({"action": "todo_list"}), &house).await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("Water plants"), "{}", read.content);
        let write = dispatch(
            "personal_os",
            &json!({"action": "todo_add", "text": "x"}),
            &house,
        )
        .await;
        assert!(write.is_error, "{}", write.content);
        assert!(write.content.contains("[BLOCKED]"), "{}", write.content);
        // House scope carries no money special-case anymore (house tools
        // removed): a read-scoped caller reads money like any other.
        let money = dispatch("personal_os", &json!({"action": "money_summary"}), &house).await;
        assert!(!money.is_error, "{}", money.content);

        // A scope without personal_os is rejected by the contract.
        let explore = context(dir.path()).with_scope("explore");
        let denied = dispatch("personal_os", &json!({"action": "overview"}), &explore).await;
        assert!(denied.is_error, "{}", denied.content);
        assert!(
            denied.content.contains("scope contract"),
            "{}",
            denied.content
        );
    }

    #[tokio::test]
    async fn subagents_cannot_ask_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let child = context(dir.path()).with_depth(1);
        let out = dispatch(
            "ask_user_question",
            &json!({"questions": [{"question": "which image source?", "options": ["svg", "photos"]}]}),
            &child,
        )
        .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("Subagents run non-interactively"),
            "{}",
            out.content
        );
        // The root agent keeps the channel.
        let root = context(dir.path()).with_depth(0);
        assert!(read_only_denial("ask_user_question", &json!({}), &root).is_none());
    }

    #[test]
    fn read_only_access_hides_write_tools_and_blocks_dispatch() {
        let read = tool_specs_for_scope_with_access("build", "explore", "read");
        let names = tool_names(&read);
        assert!(!names.contains(&"edit"));
        assert!(!names.contains(&"execute"));
        assert!(names.contains(&"read"));
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"shell"));

        // A read-only coding agent keeps the dispatcher: inner reads work,
        // inner writes hit the read-only guard.
        let read_dev = tool_specs_for_scope_with_access("build", "developer", "read");
        let dev_names = tool_names(&read_dev);
        assert!(!dev_names.contains(&"edit"));
        assert!(!dev_names.contains(&"apply_patch"));
        assert!(dev_names.contains(&"execute"));
        assert!(dev_names.contains(&"read"));

        // Specs honor the inventory read-only guard for every mutating tool
        // (the old hardcoded list leaked worktree/artifact/generate tools).
        for hidden in [
            "worktree_create",
            "worktree_remove",
            "artifact_create",
            "artifact_update",
            "artifact_delete",
            "generate_image",
            "generate_video",
        ] {
            assert!(!names.contains(&hidden), "read-only explore kept {hidden}");
        }

        // Orchestrator keeps read-only-safe orchestration tools with
        // read-only file access and loses every inventory read-blocked tool
        // (specs and dispatch agree: read_only_denial blocks them).
        let orch_read = tool_specs_for_scope_with_access("build", "orchestrator", "read");
        let orch_names = tool_names(&orch_read);
        for tool in ["workspace", "shell", "ask_user_question"] {
            assert!(
                orch_names.contains(&tool),
                "orchestrator lost {tool} with read access"
            );
        }
        for tool in [
            "create_group",
            "group_update",
            "schedule",
            "give_note",
            "canvas_mode",
            "edit",
            "create_docx",
        ] {
            assert!(
                !orch_names.contains(&tool),
                "orchestrator kept read-blocked {tool} with read access"
            );
        }
        // Other read-only scopes also lose the orchestration tools.
        assert!(!names.contains(&"schedule"));
        assert!(!names.contains(&"canvas_mode"));

        let ctx = ToolContext::new(
            std::path::Path::new("."),
            "chat",
            Arc::new(QuestionBroker::new()),
        )
        .with_access("read");
        assert!(read_only_denial("edit", &json!({"file_path": "a"}), &ctx).is_some());
        assert!(read_only_denial("bash", &json!({"command": "echo x > out.txt"}), &ctx).is_some());
        assert!(read_only_denial("bash", &json!({"command": "ls"}), &ctx).is_none());
        assert!(
            read_only_denial("bash", &json!({"command": "ls", "background": true}), &ctx).is_some()
        );
        assert!(
            read_only_denial(
                "bash",
                &json!({"command": "ls", "process_action": "kill"}),
                &ctx
            )
            .is_some()
        );
        assert!(
            read_only_denial(
                "browser_act",
                &json!({"action": "click", "selector": "a"}),
                &ctx
            )
            .is_some()
        );
        assert!(
            read_only_denial(
                "browser_act",
                &json!({"action": "extract", "selector": "a"}),
                &ctx
            )
            .is_none()
        );
        assert!(read_only_denial("browser_act", &json!({"action": "read"}), &ctx).is_none());
        assert!(
            read_only_denial(
                "browser_act",
                &json!({"action": "network", "network_action": "requests"}),
                &ctx
            )
            .is_none()
        );
        assert!(
            read_only_denial(
                "browser_act",
                &json!({"action": "network", "network_action": "route", "url": "*"}),
                &ctx
            )
            .is_some()
        );
        assert!(
            read_only_denial(
                "browser_act",
                &json!({"action": "record", "record_action": "start", "path": "a.webm"}),
                &ctx
            )
            .is_some()
        );
        assert!(read_only_denial("personal_os", &json!({"action": "overview"}), &ctx).is_none());
        assert!(read_only_denial("personal_os", &json!({"action": "todo_list"}), &ctx).is_none());
        assert!(
            read_only_denial("personal_os", &json!({"action": "money_summary"}), &ctx).is_none()
        );
        assert!(
            read_only_denial(
                "personal_os",
                &json!({"action": "money_add", "amount": 5}),
                &ctx
            )
            .is_some()
        );
        assert!(
            read_only_denial(
                "personal_os",
                &json!({"action": "todo_add", "text": "x"}),
                &ctx
            )
            .is_some()
        );

        // House reads household context but never money.
        let house = ToolContext::new(
            std::path::Path::new("."),
            "house-chat",
            Arc::new(QuestionBroker::new()),
        )
        .with_access("read")
        .with_scope("house");
        for action in ["overview", "todo_list", "food_summary", "training_summary"] {
            assert!(
                read_only_denial("personal_os", &json!({"action": action}), &house).is_none(),
                "house should read {action}"
            );
        }
        // No house money special-case: reads allowed, writes still blocked
        // by the read-only access above.
        assert!(
            read_only_denial("personal_os", &json!({"action": "money_summary"}), &house).is_none(),
            "read-scoped house may read money_summary"
        );
    }

    #[tokio::test]
    async fn plan_mode_dispatch_blocks_edits_but_allows_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = context(dir.path()).with_mode("plan");

        let edit = dispatch(
            "edit",
            &json!({"file_path": "a.txt", "old_string": "hello", "new_string": "bye"}),
            &ctx,
        )
        .await;
        assert!(edit.is_error);
        assert!(edit.content.contains("[BLOCKED]"));

        let read = dispatch("read", &json!({"file_path": "a.txt"}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
    }

    #[tokio::test]
    async fn read_image_queues_inline_vision() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("shot.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        let read = dispatch("read", &json!({"file_path": "shot.png"}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("[IMAGE]"));
        let queued = crate::screen::drain_images("test-chat");
        assert_eq!(queued.len(), 1);
        assert!(queued[0].url.starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn read_edit_and_search_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());

        let write = dispatch(
            "apply_patch",
            &json!({"input": "*** Begin Patch\n*** Add File: src/demo.txt\n+alpha\n+beta\n*** End Patch"}),
            &ctx,
        )
        .await;
        assert!(!write.is_error, "{}", write.content);

        let read = dispatch("read", &json!({"file_path": "src/demo.txt"}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("[FILE] src/demo.txt"));
        assert!(read.content.contains("alpha"));

        let edit = dispatch(
            "edit",
            &json!({
                "file_path": "src/demo.txt",
                "old_string": "beta",
                "new_string": "gamma"
            }),
            &ctx,
        )
        .await;
        assert!(!edit.is_error, "{}", edit.content);
        assert!(edit.content.contains("[OK] Edited"));

        let search = dispatch("grep", &json!({"pattern": "gamma", "path": "src"}), &ctx).await;
        assert!(!search.is_error, "{}", search.content);
        assert!(search.content.contains("src/demo.txt:2: gamma"));
    }

    #[tokio::test]
    async fn read_rejects_path_escape() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let read = dispatch("read", &json!({"file_path": "../../outside.txt"}), &ctx).await;
        assert!(read.is_error);
        assert!(read.content.contains("escapes the workspace"));
    }

    #[tokio::test]
    async fn dispatch_enforces_the_scope_contract() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let scoped = context(dir.path()).with_scope("developer");
        let out_of_scope = dispatch("read_file", &json!({"file_path": "a.txt"}), &scoped).await;
        assert!(out_of_scope.is_error, "{}", out_of_scope.content);
        // A removed name answers with its replacement in every scope, before
        // the scope check can turn it into a generic "pick a listed tool".
        assert!(
            out_of_scope.content.contains("was removed"),
            "{}",
            out_of_scope.content
        );
        assert_eq!(out_of_scope.class, Some(ToolErrorClass::Unknown));
        // A real contract tool outside the scope is a policy denial.
        let denied = dispatch("personal_os", &json!({"action": "overview"}), &scoped).await;
        assert!(denied.is_error, "{}", denied.content);
        assert!(
            denied.content.contains("scope contract"),
            "{}",
            denied.content
        );
        assert_eq!(denied.class, Some(ToolErrorClass::Blocked));
        let legacy = dispatch(
            "read_file",
            &json!({"file_path": "a.txt"}),
            &context(dir.path()),
        )
        .await;
        assert!(legacy.is_error, "{}", legacy.content);
        assert!(legacy.content.contains("was removed"), "{}", legacy.content);
        let current = dispatch("read", &json!({"file_path": "a.txt"}), &scoped).await;
        assert!(!current.is_error, "{}", current.content);
    }

    #[tokio::test]
    async fn dispatch_rejects_wrong_argument_types() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = dispatch("read", &json!({"file_path": 7}), &ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("must be string"), "{}", out.content);
    }

    #[tokio::test]
    async fn bash_returns_exit_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let result = dispatch("shell", &json!({"command": "printf 'hello'"}), &ctx).await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "hello");
        assert_eq!(result.metadata.expect("metadata")["exitCode"], 0);
    }

    #[tokio::test]
    async fn bash_supports_resumable_background_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let started = dispatch(
            "shell",
            &json!({
                "command": "sleep 0.5; printf 'session-done\\n'",
                "background": true
            }),
            &ctx,
        )
        .await;
        assert!(!started.is_error, "{}", started.content);
        let job_id = started.metadata.expect("metadata")["shellID"]
            .as_str()
            .expect("job id")
            .to_string();
        let polled = dispatch(
            "job",
            &json!({"action": "output", "job_id": job_id, "wait": true, "timeout_ms": 15000}),
            &ctx,
        )
        .await;
        assert!(!polled.is_error, "{}", polled.content);
        assert!(
            polled.content.contains("session-done"),
            "{}",
            polled.content
        );
    }

    #[tokio::test]
    async fn background_job_logs_and_kill() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let command = "printf 'bg-ready\\n'; sleep 2";
        let started = dispatch(
            "shell",
            &json!({
                "command": command,
                "background": true
            }),
            &ctx,
        )
        .await;
        assert!(!started.is_error, "{}", started.content);
        let job_id = started.metadata.expect("metadata")["shellID"]
            .as_str()
            .expect("job id")
            .to_string();

        let logs = dispatch(
            "job",
            &json!({"action": "output", "job_id": job_id, "wait": true, "timeout_ms": 15000}),
            &ctx,
        )
        .await;
        assert!(logs.content.contains("bg-ready"), "{}", logs.content);

        let killed = dispatch("job", &json!({"action": "kill", "job_id": job_id}), &ctx).await;
        assert!(!killed.is_error, "{}", killed.content);
    }

    #[tokio::test]
    async fn bash_blocks_destructive_policy_hits() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let result = dispatch(
            "bash",
            &json!({"description": "Dangerous command", "command": "rm -rf /"}),
            &ctx,
        )
        .await;
        assert!(result.is_error);
        assert!(result.content.contains("[BLOCKED]"));
    }

    #[tokio::test]
    async fn ask_user_resolves_through_broker() {
        let dir = tempfile::tempdir().unwrap();
        let broker = Arc::new(QuestionBroker::new());
        let ctx = ToolContext::new(dir.path(), "chat", broker.clone());

        let task = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                dispatch(
                    "ask_user_question",
                    &json!({
                        "questions": [{"id": "q1", "question": "Continue?"}]
                    }),
                    &ctx,
                )
                .await
            }
        });

        for _ in 0..50 {
            let pending = broker.pending_batches();
            if let Some(batch) = pending.first() {
                let batch_id = batch["batch_id"].as_str().unwrap();
                assert!(broker.answer(
                    batch_id,
                    vec![json!({"id": "q1", "selected": ["Yes"], "custom": ""})]
                ));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let result = task.await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.content,
            "User has answered your questions: \"Continue?\"=\"Yes\". You can now continue with the user's answers in mind."
        );
        assert_eq!(
            result.metadata.as_ref().unwrap()["answers"],
            json!([["Yes"]])
        );
    }
}

#[cfg(test)]
mod v2_surface_tests {
    use super::*;

    fn names_for(scope: &str) -> Vec<String> {
        tool_specs_for_scope("build", scope)
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn developer_v2_surface_matches_the_frozen_manifest() {
        let names: Vec<String> = tool_specs_for_scope("build", "developer")
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_string))
            .collect();
        let expected = [
            "shell",
            "job",
            "read",
            "apply_patch",
            "edit",
            "write",
            "glob",
            "grep",
            "webfetch",
            "ask_user_question",
            "skill",
            "spawn_agent",
            "message_agent",
            "wait_agent",
            "interrupt_agent",
            "close_agent",
            "todowrite",
            "cancel",
            "execute",
        ];
        // execute is appended last by the surface builder.
        assert_eq!(
            names,
            expected
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        );
        for legacy in [
            "read_file",
            "edit_file",
            "run_command",
            "search_code",
            "ask_user",
            "todo_write",
            "call_subagent",
            "agent",
            "memory",
            "working_directory",
            "exit_plan_mode",
            "read_image",
            "job_kill",
            "job_list",
            "job_output",
            "send_message",
            "followup_task",
        ] {
            assert!(
                !names.iter().any(|name| name == legacy),
                "legacy Developer tool {legacy}"
            );
        }
    }

    #[test]
    fn no_scope_advertises_legacy_tool_names() {
        let legacy = [
            "read_file",
            "edit_file",
            "search_code",
            "run_command",
            "ask_user",
            "call_subagent",
            "todo_write",
        ];
        for scope in [
            "developer",
            "general",
            "house",
            "dfd",
            "orchestrator",
            "devops",
            "explore",
            "ui",
            "agent",
        ] {
            let names = names_for(scope);
            for name in legacy {
                assert!(
                    !names.iter().any(|candidate| candidate == name),
                    "{scope} still advertises legacy tool {name}"
                );
            }
        }
    }

    #[test]
    fn developer_plan_mode_keeps_the_same_catalog() {
        let build: Vec<String> = tool_specs_for_scope("build", "developer")
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_string))
            .collect();
        let plan: Vec<String> = tool_specs_for_scope("plan", "developer")
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(build, plan);
    }
}

#[cfg(test)]
mod code_mode_policy_tests {
    use super::*;
    use std::collections::HashSet;

    fn names(specs: &[Value]) -> Vec<&str> {
        specs
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect()
    }

    fn coding(workspace: &std::path::Path) -> ToolContext {
        ToolContext::new(workspace, "policy-test", Arc::new(QuestionBroker::new()))
            .with_scope("developer")
            .with_mode("build")
            .with_codemode(
                Mode {
                    full: true,
                    agents: false,
                    repl: false,
                    subagent: false,
                },
                true,
            )
    }

    #[test]
    fn full_mode_hides_program_tools_and_keeps_direct_tools() {
        let specs = tool_specs_for_run_with_code_mode(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode {
                full: true,
                agents: false,
                repl: false,
                subagent: false,
            },
        );
        let names = names(&specs);
        for direct in [
            "execute",
            "job",
            "todowrite",
            "skill",
            "ask_user_question",
            "spawn_agent",
        ] {
            assert!(names.contains(&direct), "missing direct tool {direct}");
        }
        for nested in ["read", "edit", "apply_patch", "bash", "glob", "grep"] {
            assert!(!names.contains(&nested), "leaked nested tool {nested}");
        }
    }

    #[test]
    fn plain_and_unavailable_keep_the_expected_surface() {
        let plain = tool_specs_for_run_with_code_mode(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode::PLAIN,
        );
        let plain = names(&plain);
        assert!(plain.contains(&"read"));
        assert!(plain.contains(&"execute"));

        // Unavailable (`codeModeAvailable` false): no execute anywhere,
        // every tool direct. The general contract has no execute entry.
        let unavailable = tool_specs_for_run_with_code_mode(
            "build",
            "general",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode::PLAIN,
        );
        let unavailable = names(&unavailable);
        assert!(unavailable.contains(&"read"));
        assert!(!unavailable.contains(&"execute"));
    }

    #[test]
    fn removed_coder_scope_keeps_developer_codemode() {
        // Compatibility alias (mirrors `stark_core::agents`): old sessions
        // and configs on `"coder"` must not silently fall back to `Off`.
        assert!(execute_available("coder", false));
        assert!(execute_available("Coder", false));
        assert!(execute_available("dev", false));
        let direct = tool_specs_for_run_with_code_mode(
            "build",
            "coder",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode::PLAIN,
        );
        let direct_names = names(&direct);
        assert!(direct_names.contains(&"execute"), "{direct_names:?}");
        assert!(direct_names.contains(&"read"), "{direct_names:?}");
    }

    #[test]
    fn per_tool_codemode_flag_matches_opencode_opt_outs() {
        // OpenCode registers core tools with `codemode: false`; everything
        // else program-capable opts in.
        for core in ["shell", "read", "edit", "apply_patch", "glob", "grep"] {
            assert!(is_program(core), "{core} must stay program-capable");
            assert!(!is_codemode(core), "{core} must opt out of the catalog");
        }
        assert!(is_codemode("files_changed"));
        assert!(!is_codemode("execute"));
        assert!(!is_codemode("spawn_agent"));
    }

    #[test]
    fn base_codemode_keeps_core_tools_direct_and_catalogs_only_long_tail() {
        let direct = tool_specs_for_run_with_code_mode(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode::PLAIN,
        );
        let direct_names = names(&direct);
        for core in ["shell", "read", "edit", "apply_patch", "glob", "grep"] {
            assert!(direct_names.contains(&core), "base lost direct {core}");
        }
        assert!(direct_names.contains(&"execute"));
        let execute = direct
            .iter()
            .find(|spec| spec["function"]["name"] == "execute")
            .expect("execute");
        let properties = execute
            .pointer("/function/parameters/properties")
            .expect("execute properties");
        assert!(properties.get("timeout").is_none());
        assert!(properties.get("background").is_none());

        let catalog = program_specs_for_run("build", "developer", "write", None, None);
        let catalog_names = names(&catalog);
        for core in ["shell", "read", "edit", "apply_patch", "glob", "grep"] {
            assert!(
                !catalog_names.contains(&core),
                "base catalog leaked core {core}"
            );
        }
    }

    #[test]
    fn program_catalog_matches_the_dispatch_allowlist() {
        let catalog = program_specs_for_run_full("build", "developer", "write", None, None, true);
        let names = names(&catalog);
        // Full mode hides glob/grep/webfetch entirely; the rest are pinned.
        assert_eq!(
            names,
            vec![
                "shell",
                "read",
                "patch",
                "edit",
                "write",
                "opencode.models",
                "opencode.session.rename",
                "opencode.session.move",
                "opencode.session.search",
                "opencode.session.read",
                "opencode.session.create",
                "opencode.session.prompt",
                "opencode.session.interrupt",
                "opencode.worktree_create",
                "opencode.worktree_list",
                "opencode.worktree_remove",
                "opencode.list_mcp_resources",
                "opencode.read_mcp_resource",
                "opencode.list_mcp_events",
                "opencode.artifact_create",
                "opencode.artifact_read",
                "opencode.artifact_update",
                "opencode.artifact_delete",
                "generate_image",
                "generate_video",
                "classify"
            ]
        );
        for spec in &catalog {
            assert!(spec["function"]["description"].is_string());
        }
        let text = render_code_mode_catalog_full("build", "developer", "write", None, None, true);
        assert!(text.starts_with("# Code Mode"));
        assert!(
            text.contains(
                "The tools and namespaces below, and `search`, cannot be called directly"
            ),
            "{text}"
        );
        assert!(
            text.contains("Tools with signatures below are ready to call on `tools`"),
            "{text}"
        );
        assert!(text.contains("tools.read({"));
        assert!(text.contains("path: string,"));
        assert!(text.contains(": Promise<string | null>"));
        assert!(!text.contains("tools.spawn_agent("), "{text}");
    }

    #[test]
    fn program_catalog_honors_the_agent_allowlist() {
        let allowed = vec!["read".to_string()];
        let catalog =
            program_specs_for_run_full("build", "developer", "write", Some(&allowed), None, true);
        assert_eq!(names(&catalog), vec!["read"]);

        // The dispatcher is implicit: an allowlist that names only nested
        // tools still leaves `execute` as the direct entry point.
        let direct = tool_specs_for_run_with_code_mode(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            Some(&allowed),
            None,
            Mode {
                full: true,
                agents: false,
                repl: false,
                subagent: false,
            },
        );
        assert_eq!(names(&direct), vec!["execute"]);
    }

    #[tokio::test]
    async fn direct_program_calls_are_repaired_inside_execute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "repair me").unwrap();
        let ctx = coding(dir.path());
        let outcome = dispatch("read", &json!({"file_path": "a.txt"}), &ctx).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.starts_with(
                "<tool-repair>
There is no \"read\" tool"
            ),
            "{}",
            outcome.content
        );
        assert!(outcome.content.contains("repair me"), "{}", outcome.content);
    }

    #[tokio::test]
    async fn input_blocks_reach_the_program_as_inputs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "from inputs").unwrap();
        let ctx = coding(dir.path());
        let outcome = dispatch(
            "execute",
            &json!({"code": "// @input: p <<'EOF'\na.txt\nEOF\nreturn await tools.read({ file_path: inputs.p });"}),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("from inputs"),
            "{}",
            outcome.content
        );
        assert_eq!(
            outcome.metadata.as_ref().and_then(|m| m["error"].as_bool()),
            None,
            "{outcome:?}"
        );

        let duplicate = dispatch(
            "execute",
            &json!({"code": "// @input: a <<'EOF'\nx\nEOF\n// @input: a <<'EOF'\ny\nEOF\nreturn 1;"}),
            &ctx,
        )
        .await;
        assert_eq!(
            duplicate
                .metadata
                .as_ref()
                .and_then(|m| m["error"].as_bool()),
            Some(true)
        );
        assert!(
            duplicate
                .content
                .contains("duplicate input block name \"a\" (line 4, col 1)"),
            "{}",
            duplicate.content
        );
    }

    #[tokio::test]
    async fn opencode_fetch_reaches_the_in_process_api_hook() {
        // The server installs its router here in production; a fake stands
        // in so the whole worker -> host -> API path is exercised.
        crate::install_api_fetch_hook(Arc::new(|request| {
            Box::pin(async move {
                assert_eq!(request.method, "GET");
                assert_eq!(request.path, "/api/ping");
                Ok(crate::ApiFetchResponse {
                    status: 200,
                    headers: vec![("content-type".to_string(), "text/plain".to_string())],
                    body: b"pong".to_vec(),
                })
            })
        }));
        let dir = tempfile::tempdir().unwrap();
        let ctx = coding(dir.path());
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            dispatch(
                "execute",
                &json!({"code": "const r = await fetch('opencode:///api/ping'); return await r.text();"}),
                &ctx,
            ),
        )
        .await
        .expect("opencode fetch timed out");
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("pong"), "{}", outcome.content);
    }

    #[tokio::test]
    async fn cross_session_and_worktree_tools_dispatch() {
        use crate::CrossSessionError;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = seen.clone();
        crate::set_cross_session_hook(Arc::new(move |operation, args| {
            let seen = seen_hook.clone();
            Box::pin(async move {
                seen.lock().unwrap().push((operation.clone(), args.clone()));
                match operation.as_str() {
                    "create" => Ok(json!({"sessionID": "chat-new", "directory": "/tmp/new"})),
                    "prompt" => Ok(json!({"delivered": true})),
                    _ => Err(CrossSessionError::Wrapped("unknown operation".to_string())),
                }
            })
        }));
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let caller = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "caller",
                "model",
            )
            .await
            .unwrap();
        let caller_id = caller["id"].as_str().unwrap().to_string();
        let target = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "target",
                "model",
            )
            .await
            .unwrap();
        let target_id = target["id"].as_str().unwrap().to_string();
        let ctx = ToolContext::new(
            dir.path(),
            caller_id.clone(),
            Arc::new(QuestionBroker::new()),
        )
        .with_scope("developer")
        .with_workspace_id("ws-harness");
        let created = dispatch(
            "opencode.session.create",
            &json!({"directory": dir.path().to_string_lossy(), "prompt": "hi"}),
            &ctx,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        assert_eq!(created.metadata.unwrap()["sessionID"], "chat-new");
        let prompted = dispatch(
            "opencode.session.prompt",
            &json!({"sessionID": target_id, "text": "hello", "queue": true}),
            &ctx,
        )
        .await;
        assert!(!prompted.is_error, "{}", prompted.content);
        assert_eq!(prompted.metadata.unwrap(), json!({"delivered": true}));
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls[0].0, "create");
        assert_eq!(calls[1].0, "prompt");
        assert_eq!(calls[1].1["delivery"], "queue");
        assert_eq!(
            calls[1].1["metadata"]["sessionOrigin"]["sessionID"],
            caller_id
        );

        let listed = dispatch("opencode.worktree_list", &json!({}), &ctx).await;
        assert!(listed.is_error);
        assert_eq!(listed.content, "Unable to list worktrees");
        let invalid = dispatch("opencode.worktree_create", &json!({"name": "  "}), &ctx).await;
        assert!(invalid.is_error);
        assert!(
            invalid.content.contains("non-empty string"),
            "{}",
            invalid.content
        );
        let invalid_remove =
            dispatch("opencode.worktree_remove", &json!({"directory": ""}), &ctx).await;
        assert!(invalid_remove.is_error);
        assert!(
            invalid_remove.content.contains("non-empty string"),
            "{}",
            invalid_remove.content
        );
    }

    #[tokio::test]
    async fn repl_bindings_persist_across_execute_calls() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = coding(dir.path()).with_codemode(
            Mode {
                full: true,
                agents: false,
                repl: true,
                subagent: false,
            },
            true,
        );
        let first = dispatch("execute", &json!({"code": "const z = 41;"}), &ctx).await;
        assert!(!first.is_error, "{}", first.content);
        let second = dispatch("execute", &json!({"code": "return z + 1;"}), &ctx).await;
        assert!(!second.is_error, "{}", second.content);
        assert!(second.content.contains("42"), "{}", second.content);
    }

    #[tokio::test]
    async fn nested_calls_reject_direct_only_tools() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = coding(dir.path()).with_in_program(true);
        let outcome = dispatch(
            "spawn_agent",
            &json!({"task_name": "nested", "message": "x"}),
            &ctx,
        )
        .await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(
            outcome
                .content
                .contains("cannot be called from inside execute"),
            "{}",
            outcome.content
        );

        let ctx = coding(dir.path());
        let off = ctx.with_codemode(Mode::PLAIN, false);
        let outcome = dispatch("execute", &json!({"code": "return 1;"}), &off).await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("Code Mode is disabled"),
            "{}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn plan_mode_programs_run_reads_but_block_writes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "plan read").unwrap();
        let ctx = coding(dir.path()).with_mode("plan");
        let read = dispatch(
            "execute",
            &json!({"code": "return tools.read({ file_path: 'a.txt' });"}),
            &ctx,
        )
        .await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("plan read"), "{}", read.content);

        let write = dispatch(
            "execute",
            &json!({"code": "return tools.edit({ file_path: 'a.txt', old_string: 'plan', new_string: 'build' });"}),
            &ctx,
        )
        .await;
        assert_eq!(
            write.metadata.as_ref().and_then(|m| m["error"].as_bool()),
            Some(true)
        );
        assert!(write.content.contains("[BLOCKED]"), "{}", write.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "plan read"
        );
    }

    #[tokio::test]
    async fn read_only_programs_read_but_cannot_edit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "read only").unwrap();
        let ctx = coding(dir.path()).with_access("read");
        let read = dispatch(
            "execute",
            &json!({"code": "return tools.read({ file_path: 'a.txt' });"}),
            &ctx,
        )
        .await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("read only"), "{}", read.content);
        assert!(
            !read.content.contains("<tool-repair>"),
            "nested program calls must not be repaired: {}",
            read.content
        );

        let write = dispatch(
            "execute",
            &json!({"code": "return tools.edit({ file_path: 'a.txt', old_string: 'read', new_string: 'write' });"}),
            &ctx,
        )
        .await;
        assert_eq!(
            write.metadata.as_ref().and_then(|m| m["error"].as_bool()),
            Some(true)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "read only"
        );
    }

    #[tokio::test]
    async fn full_codemode_bun_and_fetch_cross_the_rust_host() {
        let dir = tempfile::tempdir().unwrap();
        let manager = crate::WorkerManager::local(dir.path());
        let ctx = coding(dir.path()).with_worker_manager(manager);
        let outcome = dispatch(
            "execute",
            &json!({
                "code": "await Bun.write('sub/dir/out.txt', 'hello'); const text = await Bun.file('sub/dir/out.txt').text(); const files = new Bun.Glob('**/*.txt').scanSync(); const fetched = await (await fetch('data:text/plain,hi')).text(); return { text, files, fetched };"
            }),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/dir/out.txt")).unwrap(),
            "hello"
        );
        assert!(
            outcome.content.contains("\"text\":\"hello\""),
            "{}",
            outcome.content
        );
        assert!(outcome.content.contains("out.txt"), "{}", outcome.content);
        assert!(
            outcome.content.contains("\"fetched\":\"hi\""),
            "{}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn execute_on_keeps_its_own_inventory_after_another_initialize() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "inventory a").unwrap();
        let ctx_a = coding(dir.path()).with_in_program(true);
        let defs_a = codemode::tool_defs_for_context(&ctx_a);
        // A different session with no program tools initializes last.
        let ctx_b = coding(dir.path())
            .with_in_program(true)
            .with_allowed_tools(Some(Vec::new()));
        let defs_b = codemode::tool_defs_for_context(&ctx_b);
        assert!(!defs_a.is_empty());
        assert!(defs_b.is_empty());

        let manager = crate::WorkerManager::local(dir.path());
        manager.initialize(&defs_a).await.unwrap();
        manager.initialize(&defs_b).await.unwrap();
        let inner = manager.prepare().await.unwrap();
        let result = manager
            .execute_on(
                inner,
                "run_inventory_a",
                &ctx_a,
                &codemode::worker::ExecuteRequest {
                    code: "return await tools.read({ file_path: 'a.txt' });".to_string(),
                    full: false,
                    agents: false,
                    repl: false,
                    inputs: None,
                    collision: None,
                },
                &defs_a,
            )
            .await
            .unwrap();
        assert!(!result.error, "{}", result.text);
        assert!(result.text.contains("inventory a"), "{}", result.text);
        assert!(
            !result.text.contains("<tool-repair>"),
            "the other inventory's initialize must not change this call: {}",
            result.text
        );
    }

    #[tokio::test]
    async fn code_mode_workers_are_isolated_per_chat() {
        let dir = tempfile::tempdir().unwrap();
        let manager_a = crate::WorkerManager::for_chat(dir.path(), "chat-a");
        let manager_b = crate::WorkerManager::for_chat(dir.path(), "chat-b");
        let cleanup_a = manager_a.clone();
        let cleanup_b = manager_b.clone();
        assert!(!Arc::ptr_eq(&manager_a, &manager_b));
        assert!(Arc::ptr_eq(
            &manager_a,
            &crate::WorkerManager::for_chat(dir.path(), "chat-a")
        ));

        let ctx_a = coding(dir.path()).with_worker_manager(manager_a);
        let cancel = ctx_a.cancel.clone();
        let blocking = tokio::spawn(async move {
            dispatch(
                "execute",
                &json!({"code": "for (;;) {}", "timeout": 600_000}),
                &ctx_a,
            )
            .await
        });
        // Let A start its synchronous loop before testing B.
        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;

        // Chat B must keep working while A is stuck.
        let ctx_b = coding(dir.path()).with_worker_manager(manager_b);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            dispatch("execute", &json!({"code": "return 2"}), &ctx_b),
        )
        .await
        .expect("chat B must not wait on chat A");
        assert!(!out.is_error, "{}", out.content);

        cancel.cancel();
        let out = tokio::time::timeout(std::time::Duration::from_secs(15), blocking)
            .await
            .expect("chat A cancel must not hang")
            .unwrap();
        assert_eq!(out.class, Some(ToolErrorClass::Cancelled));
        cleanup_a.shutdown().await;
        cleanup_b.shutdown().await;
    }

    #[tokio::test]
    async fn execute_short_circuits_an_already_cancelled_run() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = coding(dir.path()).with_cancel(cancel);
        let out = dispatch("execute", &json!({"code": "return 1"}), &ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert_eq!(
            out.class,
            Some(ToolErrorClass::Cancelled),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn cancel_kills_an_unresponsive_worker_and_respawns() {
        let dir = tempfile::tempdir().unwrap();
        let manager = crate::WorkerManager::local(dir.path());
        let ctx = coding(dir.path()).with_worker_manager(manager.clone());
        let cancel = ctx.cancel.clone();
        let started = dir.path().join("started.txt");
        let task = tokio::spawn(async move {
            dispatch(
                "execute",
                &json!({
                    "code": "await Bun.write('started.txt', '1'); for (;;) {}",
                    "timeout": 600_000
                }),
                &ctx,
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while !started.is_file() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the program never reached its loop"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let cancelled_at = tokio::time::Instant::now();
        cancel.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), task)
            .await
            .expect("cancel must not hang on a synchronous program")
            .unwrap();
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.class,
            Some(ToolErrorClass::Cancelled),
            "{}",
            outcome.content
        );
        assert!(
            cancelled_at.elapsed() < std::time::Duration::from_secs(12),
            "cancel took {:?}",
            cancelled_at.elapsed()
        );

        // The killed child must be replaced lazily, not leave a dead manager.
        let ctx = coding(dir.path()).with_worker_manager(manager);
        let out = dispatch("execute", &json!({"code": "return 1"}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains('1'), "{}", out.content);
    }

    #[tokio::test]
    async fn execute_results_use_opencode_truncation_and_spill() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = coding(dir.path()).with_worker_manager(crate::WorkerManager::local(dir.path()));
        let outcome = dispatch(
            "execute",
            &json!({
                "code": "return Array.from({ length: 3000 }, (_, i) => 'line ' + i).join('\\n');"
            }),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome
                .content
                .contains("[showing lines 1-2000 of 3000; full output saved to"),
            "{}",
            outcome.content
        );
        let metadata = outcome.metadata.expect("metadata");
        // Upstream ExecuteOutput metadata carries no truncation keys; the
        // spill path lives in the notice text itself.
        assert!(metadata.get("truncated").is_none(), "{metadata}");
        assert!(metadata.get("outputPath").is_none(), "{metadata}");
        let path = outcome
            .content
            .split("full output saved to ")
            .nth(1)
            .expect("spill path in notice")
            .trim_end_matches(['\n', ']'])
            .trim_end()
            .to_string();
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.starts_with("line 0\n"));
        assert!(full.ends_with("line 2999"));
    }

    #[tokio::test]
    async fn suspended_background_job_resumes_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "resume me").unwrap();
        let manager = crate::WorkerManager::for_chat(dir.path(), "policy-test");
        let worker_manager = manager.clone();
        let ctx = coding(dir.path()).with_worker_manager(manager);
        let outcome = dispatch(
            "execute",
            &json!({
                "background": true,
                "code": "let x = 0; while (x < 400) { await tools.read({ file_path: 'a.txt' }); x++; } return String(x);"
            }),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let run_id = outcome.metadata.as_ref().unwrap()["jobID"]
            .as_str()
            .unwrap()
            .to_string();

        // Hand off. A single upstream suspend attempt fails while a host
        // call is in flight, so the test retries until one lands between
        // calls (production shutdown gets exactly one attempt per run).
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mut saved = 0;
        for _attempt in 0..3 {
            saved = crate::suspend_code_mode_jobs(dir.path()).await;
            if saved == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(saved, 1, "one run suspended");

        let resumable = crate::recover_resumable_code_mode_jobs(dir.path());
        assert_eq!(resumable.len(), 1);
        assert_eq!(resumable[0].id, run_id);
        assert!(resumable[0].snapshot);
        assert!(resumable[0].full);
        assert!(crate::recover_code_mode_notices(dir.path()).is_empty());

        let notice = crate::resume_code_mode_job_and_finish(dir.path(), &resumable[0])
            .await
            .expect("resume")
            .expect("completion notice");
        assert!(notice.contains("400"), "{notice}");
        // Snapshot spent and job row settled on resume.
        assert!(crate::recover_resumable_code_mode_jobs(dir.path()).is_empty());
        // Kill the shared worker so it cannot hold the test harness pipe.
        worker_manager.shutdown().await;
    }

    #[tokio::test]
    async fn background_job_results_are_truncated_and_delivered_once() {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = notices.clone();
        let ctx = coding(dir.path())
            .with_worker_manager(crate::WorkerManager::local(dir.path()))
            .with_background_hook(Some(Arc::new(move |message| {
                captured.lock().unwrap().push(message);
            })));
        let outcome = dispatch(
            "execute",
            &json!({
                "background": true,
                "code": "return Array.from({ length: 3000 }, (_, i) => 'line ' + i).join('\\n');"
            }),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("started in the background"),
            "{}",
            outcome.content
        );

        let mut message = String::new();
        for _ in 0..100 {
            if let Some(first) = notices.lock().unwrap().first().cloned() {
                message = first;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            message.contains("[showing lines 1-2000 of 3000; full output saved to"),
            "{message}"
        );
        assert!(
            message.contains("<background-result kind=\"codemode\""),
            "{message}"
        );

        // The delivered row is gone; only the spill file remains.
        let rows = std::fs::read_dir(dir.path().join(".deep_agents/codemode"))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        assert_eq!(rows, 0, "delivered job rows left: {rows}");
        let spill = std::fs::read_dir(dir.path().join(".deep_agents/tool-output")).unwrap();
        assert!(
            spill
                .flatten()
                .any(|entry| { entry.file_name().to_string_lossy().starts_with("tool_") })
        );
    }

    #[tokio::test]
    async fn foreground_timeout_moves_the_script_to_the_background() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = socket.read(&mut buffer).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        });

        let dir = tempfile::tempdir().unwrap();
        let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = notices.clone();
        let deltas: Arc<Mutex<Vec<stark_contract::Delta>>> = Arc::new(Mutex::new(Vec::new()));
        let progress = deltas.clone();
        let ctx = coding(dir.path())
            .with_worker_manager(crate::WorkerManager::local(dir.path()))
            .with_code_delta(Arc::new(move |delta| {
                progress.lock().unwrap().push(delta);
            }))
            .with_background_hook(Some(Arc::new(move |message| {
                captured.lock().unwrap().push(message);
            })));
        let outcome = dispatch(
            "execute",
            &json!({
                "timeout": 50,
                "code": format!(
                    "const text = await (await fetch('http://{address}/')).text(); await Bun.write('late.txt', text); return text;"
                )
            }),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let job_id = outcome
            .metadata
            .as_ref()
            .and_then(|metadata| metadata["jobID"].as_str())
            .expect("job id");
        assert!(job_id.starts_with("cm_"));
        assert!(outcome.content.contains("still running"));

        let mut delivered = false;
        for _ in 0..80 {
            if !notices.lock().unwrap().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(delivered, "no background notice");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("late.txt")).unwrap(),
            "ok"
        );
        let message = notices.lock().unwrap().first().cloned().unwrap_or_default();
        assert!(
            message.contains("<background-result kind=\"codemode\""),
            "{message}"
        );
        assert!(message.contains("ok"), "{message}");

        let progress: Vec<stark_contract::Delta> = deltas.lock().unwrap().clone();
        assert!(
            progress.iter().any(|delta| {
                delta.kind == "tool_progress"
                    && delta
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata["toolCalls"].as_array())
                        .is_some_and(|calls| calls.iter().any(|call| call["tool"] == "fetch"))
            }),
            "{progress:?}"
        );
    }

    #[tokio::test]
    async fn full_codemode_bun_writes_respect_plan_and_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = coding(dir.path())
            .with_mode("plan")
            .with_worker_manager(crate::WorkerManager::local(dir.path()));
        let outcome = dispatch(
            "execute",
            &json!({"code": "await Bun.write('blocked.txt', 'no'); return 'unreachable';"}),
            &ctx,
        )
        .await;
        assert_eq!(
            outcome
                .metadata
                .as_ref()
                .and_then(|value| value["error"].as_bool()),
            Some(true)
        );
        assert!(outcome.content.contains("[BLOCKED]"), "{}", outcome.content);
        assert!(!dir.path().join("blocked.txt").exists());

        let read_only = coding(dir.path())
            .with_access("read")
            .with_worker_manager(crate::WorkerManager::local(dir.path()));
        let outcome = dispatch(
            "execute",
            &json!({"code": "await Bun.write('blocked.txt', 'no'); return 'unreachable';"}),
            &read_only,
        )
        .await;
        assert_eq!(
            outcome
                .metadata
                .as_ref()
                .and_then(|value| value["error"].as_bool()),
            Some(true)
        );
        assert!(outcome.content.contains("Read-only"), "{}", outcome.content);
        assert!(!dir.path().join("blocked.txt").exists());
    }

    #[test]
    fn full_codemode_matches_the_opencode_surface() {
        let direct = tool_specs_for_run_with_code_mode_full(
            "build",
            "developer",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode {
                full: true,
                agents: false,
                repl: false,
                subagent: false,
            },
        );
        let direct_names = names(&direct);
        assert_eq!(direct_names.last(), Some(&"execute"), "{direct_names:?}");
        assert!(!direct_names.contains(&"read"), "{direct_names:?}");
        assert!(!direct_names.contains(&"edit"), "{direct_names:?}");
        assert!(!direct_names.contains(&"shell"), "{direct_names:?}");
        assert!(!direct_names.contains(&"glob"), "{direct_names:?}");
        assert!(!direct_names.contains(&"grep"), "{direct_names:?}");

        let execute = direct
            .iter()
            .find(|spec| spec["function"]["name"] == "execute")
            .expect("execute");
        let properties = execute
            .pointer("/function/parameters/properties")
            .expect("execute properties");
        assert!(properties.get("timeout").is_some());
        assert!(properties.get("background").is_some());
        assert!(properties.get("max_tool_calls").is_none());
        assert!(
            execute["function"]["description"]
                .as_str()
                .unwrap()
                .contains("Bun.file")
        );

        let program = program_specs_for_run_full("build", "developer", "write", None, None, true);
        let program_names = names(&program);
        assert!(program_names.contains(&"read"), "{program_names:?}");
        assert!(program_names.contains(&"edit"), "{program_names:?}");
        assert!(program_names.contains(&"shell"), "{program_names:?}");
        assert!(!program_names.contains(&"glob"), "{program_names:?}");
        assert!(!program_names.contains(&"grep"), "{program_names:?}");
        let bash = program
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .expect("shell");
        assert!(
            bash.pointer("/function/parameters/properties")
                .unwrap()
                .get("run_in_background")
                .is_none()
        );

        let catalog =
            render_code_mode_catalog_full("build", "developer", "write", None, None, true);
        assert!(catalog.contains("tools.read({"), "{catalog}");
        assert!(
            catalog.contains(
                "tools.patch(/** The full patch text describing add, update, and delete operations */ patchText: string): Promise<string | null>"
            ),
            "{catalog}"
        );
        assert!(!catalog.contains("tools.apply_patch"), "{catalog}");
        assert!(!catalog.contains("tools.glob("), "{catalog}");
        assert!(!catalog.contains("tools.grep("), "{catalog}");
    }

    #[test]
    fn custom_scope_with_execute_in_tools_gets_plain_code_mode() {
        let tools = vec![
            "read".to_string(),
            "files_changed".to_string(),
            "execute".to_string(),
        ];
        let direct = tool_specs_for_run_with_code_mode(
            "build",
            "backend",
            "read",
            &HashSet::new(),
            Some(&tools),
            Some(&[]),
            Mode::PLAIN,
        );
        let direct_names = names(&direct);
        assert!(direct_names.contains(&"read"), "{direct_names:?}");
        assert!(direct_names.contains(&"execute"), "{direct_names:?}");
        assert!(!direct_names.contains(&"files_changed"), "{direct_names:?}");
        let program =
            program_specs_for_run_full("build", "backend", "read", Some(&tools), Some(&[]), false);
        let program_names = names(&program);
        assert!(
            program_names.contains(&"files_changed"),
            "{program_names:?}"
        );
        assert!(!program_names.contains(&"execute"), "{program_names:?}");
    }

    #[test]
    fn custom_scope_is_closed_by_its_acl() {
        let tools = vec!["read".to_string(), "grep".to_string()];
        let specs = tool_specs_for_run_with_code_mode(
            "build",
            "backend",
            "read",
            &HashSet::new(),
            Some(&tools),
            Some(&[]),
            Mode::PLAIN,
        );
        let names = names(&specs);
        assert_eq!(names, vec!["read", "grep"]);
        assert!(!names.contains(&"edit"));
        // A custom scope with no explicit ACL must expose nothing, not the
        // whole built-in inventory.
        let none = tool_specs_for_run_with_code_mode(
            "build",
            "backend",
            "write",
            &HashSet::new(),
            None,
            None,
            Mode::PLAIN,
        );
        assert!(names_of(&none).is_empty());
    }

    #[tokio::test]
    async fn model_facing_calls_normalize_to_internal_dispatch_keys() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "test-chat", Arc::new(QuestionBroker::new()))
            .with_scope("developer");
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        // Upstream read uses `path`, not `file_path`.
        let read = dispatch("read", &json!({"path": "a.txt"}), &ctx).await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("hello"), "{}", read.content);
        // Upstream edit uses `path`, `oldString`, `newString`, `replaceAll`.
        let edit = dispatch(
            "edit",
            &json!({"path": "a.txt", "oldString": "hello", "newString": "world"}),
            &ctx,
        )
        .await;
        assert!(!edit.is_error, "{}", edit.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "world\n"
        );
        // Upstream patch uses `patchText`; Stark's patch grammar is unchanged.
        let patch = dispatch(
            "patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: b.txt\n+created\n*** End Patch"}),
            &ctx,
        )
        .await;
        assert!(!patch.is_error, "{}", patch.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "created\n"
        );
    }

    #[test]
    fn program_catalog_applies_upstream_model_visibility() {
        let gpt = program_specs_for_run_full_with_model(
            "build",
            "developer",
            "write",
            None,
            None,
            true,
            Some("gpt-5-codex"),
        );
        let gpt_names = names(&gpt);
        assert!(gpt_names.contains(&"patch"), "{gpt_names:?}");
        assert!(!gpt_names.contains(&"edit"), "{gpt_names:?}");
        assert!(!gpt_names.contains(&"write"), "{gpt_names:?}");
        let deepseek = program_specs_for_run_full_with_model(
            "build",
            "developer",
            "write",
            None,
            None,
            true,
            Some("deepseek-v4.1-flash"),
        );
        let deepseek_names = names(&deepseek);
        assert!(deepseek_names.contains(&"edit"), "{deepseek_names:?}");
        assert!(deepseek_names.contains(&"write"), "{deepseek_names:?}");
        assert!(!deepseek_names.contains(&"patch"), "{deepseek_names:?}");
        assert!(
            deepseek_names.contains(&"opencode.artifact_create"),
            "{deepseek_names:?}"
        );
        assert!(
            !deepseek_names.contains(&"artifact_create"),
            "{deepseek_names:?}"
        );

        let gpt_catalog = render_code_mode_catalog_full_with_model(
            "build",
            "developer",
            "write",
            None,
            None,
            true,
            Some("gpt-5-codex"),
        );
        assert!(gpt_catalog.contains("tools.patch("), "{gpt_catalog}");
        assert!(!gpt_catalog.contains("tools.edit({"), "{gpt_catalog}");
        let deepseek_catalog = render_code_mode_catalog_full_with_model(
            "build",
            "developer",
            "write",
            None,
            None,
            true,
            Some("deepseek-v4.1-flash"),
        );
        assert!(
            deepseek_catalog.contains("tools.edit({"),
            "{deepseek_catalog}"
        );
        assert!(
            !deepseek_catalog.contains("tools.patch("),
            "{deepseek_catalog}"
        );
        assert!(
            !deepseek_catalog.contains("tools.artifact_create("),
            "{deepseek_catalog}"
        );
    }

    #[tokio::test]
    async fn code_mode_program_calls_use_projected_names_and_args() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello from program").unwrap();
        let manager = crate::WorkerManager::local(dir.path());
        let ctx = coding(dir.path()).with_worker_manager(manager.clone());
        let outcome = dispatch(
            "execute",
            &json!({
                "code": "const read = await tools.read({ path: 'a.txt' }); await tools.patch(\"*** Begin Patch\\n*** Add File: b.txt\\n+created in program\\n*** End Patch\"); return read;"
            }),
            &ctx,
        )
        .await;
        manager.shutdown().await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("hello from program"),
            "{}",
            outcome.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "created in program\n"
        );
    }

    fn names_of(specs: &[serde_json::Value]) -> Vec<String> {
        specs
            .iter()
            .filter_map(|spec| {
                spec.get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }
}
