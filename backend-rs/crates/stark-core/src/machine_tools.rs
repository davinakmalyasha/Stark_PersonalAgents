//! Machine tools — ports of upstream
//! `packages/core/src/tool/plugin/machine.ts` (`machine.list/copy/
//! move/forward/unforward`) and `tool/plugin/cd.ts` (`cd`), behind
//! the `machines` flag (MIT, OpenCode authors).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/tool/plugin/machine.ts):
//! - Two-machine transfers use the home-brokered peer link
//!   (`peer-receive`/`peer-send`), matching upstream; transfers with
//!   this server stream through the server (temp-file + atomic move).
//! - `machine.forward`/`unforward` assert the canonical permission
//!   service action `machine_forward` when an asker is attached; the
//!   legacy path falls back to the broker question surface (no
//!   persisted permission rules).

use std::path::PathBuf;

use serde_json::{Value, json};

use stark_store::ChatStore;
use stark_tools::{ToolContext, ToolOutcome};

use crate::RunContext;

/// Upstream namespace description, verbatim (plugin/machine.ts).
pub const MACHINE_NAMESPACE_DESCRIPTION: &str = "The other computers this server can work on. See which machines exist and which are connected, to pick one or to run the same thing on several. Use a machine by naming it in a path, such as `gpu:~/project`, for the file tools or as the shell tool's workdir. Copy or move a file between two machines, or between a machine and this server (an unprefixed path, or `local:...`), or map a port on one to a port on another. Two machines connect to each other directly for a transfer; a transfer with this server streams through the server.";

/// Dynamic specs pushed into run-loop tool lists while the
/// `machines` flag is on (upstream registers only then; the
/// namespace itself is implicit in the `machine.` names).
pub fn machine_tool_specs() -> Vec<Value> {
    if !stark_config::flags::enabled("machines") {
        return Vec::new();
    }
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "machine_list",
                "description": "List the machines: each one's name (`id`) and `status`: `online` with its system, chip and worker version (`os`, `arch`, `version`), `offline`, `unpaired` while it is still waiting to join, or `incompatible` with the `reason` its worker was refused.",
                "parameters": {"type": "object", "properties": {}, "required": []}
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "machine_copy",
                "description": "Copy one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. Only single files, not directories.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "from": {"type": "string", "description": "The file to read: a machine path such as `gpu:~/data.bin`, or on this server such as `/tmp/data.bin`."},
                        "to": {"type": "string", "description": "Where it goes: on a machine such as `pro:/srv/data.bin`, or on this server such as `/tmp/data.bin` (or `local:~/data.bin`). Its directory must exist; a file there is replaced."}
                    },
                    "required": ["from", "to"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "machine_move",
                "description": "Move one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. The source is removed once the copy is written. Only single files, not directories.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "from": {"type": "string", "description": "The file to move: a machine path such as `gpu:~/data.bin`, or on this server such as `/tmp/data.bin`."},
                        "to": {"type": "string", "description": "Where it goes: on a machine such as `pro:/srv/data.bin`, or on this server such as `/tmp/data.bin` (or `local:~/data.bin`). Its directory must exist; a file there is replaced."}
                    },
                    "required": ["from", "to"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "machine_forward",
                "description": "Map a loopback port on one machine to a loopback port on another: each connection to `from` reaches `to`, directly between the two machines, until `machine.unforward` or either machine disconnects. Returns the forward's id.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "from": {
                            "type": "object",
                            "description": "The machine and loopback port to listen on",
                            "properties": {
                                "machine": {"type": "string"},
                                "port": {"type": "integer", "minimum": 1, "maximum": 65535}
                            },
                            "required": ["machine", "port"]
                        },
                        "to": {
                            "type": "object",
                            "description": "The machine and loopback port each connection reaches",
                            "properties": {
                                "machine": {"type": "string"},
                                "port": {"type": "integer", "minimum": 1, "maximum": 65535}
                            },
                            "required": ["machine", "port"]
                        }
                    },
                    "required": ["from", "to"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "machine_unforward",
                "description": "End a forward `machine.forward` started.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "The id `machine.forward` returned"}
                    },
                    "required": ["id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "cd",
                "description": "Change this session's working directory. Plain paths resolve in the current working directory's environment; use `local:/path` (or `null` to reset to the session default) to return to the server host, `gpu:/work/app` for a paired computer, or `wrk_…:/workspace` for a sandbox. Takes effect from the next step (other tool calls in the same step keep the current working directory). Loads the new directory's AGENTS.md automatically; project .opencode/ plugins stay with the session's Location.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": ["string", "null"],
                            "description": "Target directory: a path in the current working directory's environment (absolute, relative, or ~/…), an explicit computer path (`local:/path`, `gpu:/work/app`, `gpu:~/project`, or `wrk_…:/workspace`), or `null` to reset to the session's default directory."
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
    ]
}

pub fn push_machine_tool_specs(specs: &mut Vec<Value>) {
    for spec in machine_tool_specs() {
        let name = spec["function"]["name"].as_str().unwrap_or("");
        if !specs
            .iter()
            .any(|existing| existing["function"]["name"] == name)
        {
            specs.push(spec);
        }
    }
}

/// One resolved transfer endpoint (upstream `FileAccess.Target`
/// reduced to what relayCopy needs).
#[derive(Clone, Debug)]
enum Endpoint {
    /// This server's filesystem (absolute local path).
    Local(PathBuf),
    /// A machine's filesystem (machine name + inner path).
    Machine { name: String, inner: String },
}

impl Endpoint {
    fn resource(&self) -> String {
        match self {
            Endpoint::Local(path) => path.to_string_lossy().replace('\\', "/"),
            Endpoint::Machine { name, inner } => format!("{name}:{inner}"),
        }
    }

    fn same_machine(&self, other: &Endpoint) -> bool {
        match (self, other) {
            (Endpoint::Local(_), Endpoint::Local(_)) => true,
            (Endpoint::Machine { name: a, .. }, Endpoint::Machine { name: b, .. }) => a == b,
            _ => false,
        }
    }
}

async fn resolve_endpoint(
    store: &ChatStore,
    ctx: &RunContext,
    raw: &str,
) -> Result<Endpoint, String> {
    let parsed = crate::machine_path::parse_machine_path(raw)?;
    match parsed {
        crate::machine_path::MachinePath::Local(path) => {
            if path.is_absolute() {
                Ok(Endpoint::Local(path))
            } else {
                Ok(Endpoint::Local(ctx.workspace.join(path)))
            }
        }
        crate::machine_path::MachinePath::Workspace { id, rel } => {
            let _ = store;
            Err(format!(
                "workspace sandbox '{id}' transfers are not supported ({rel})"
            ))
        }
        crate::machine_path::MachinePath::Machine { name, inner } => {
            Ok(Endpoint::Machine { name, inner })
        }
    }
}

async fn call_worker_fs_endpoint(name: &str, request: Value) -> Result<Value, String> {
    let Some(connection) = crate::machine_link::live_connection(name) else {
        return Err(format!(
            "Lost connection to {name}. The command may or may not have started."
        ));
    };
    crate::machine_driver::call_fs(&connection, request)
        .await
        .map_err(|error| error.message)
}

async fn endpoint_stat(endpoint: &Endpoint) -> Result<Option<String>, String> {
    match endpoint {
        Endpoint::Local(path) => match tokio::fs::metadata(path).await {
            Ok(metadata) => Ok(Some(
                if metadata.is_dir() {
                    "directory"
                } else {
                    "file"
                }
                .to_string(),
            )),
            Err(_) => Ok(None),
        },
        Endpoint::Machine { name, inner } => {
            let Ok(reply) =
                call_worker_fs_endpoint(name, json!({"call": "stat", "path": inner})).await
            else {
                return Ok(None);
            };
            if reply.get("ok").and_then(Value::as_bool) != Some(true) {
                return Ok(None);
            }
            Ok(reply
                .get("result")
                .and_then(|result| result.get("type"))
                .and_then(Value::as_str)
                .map(str::to_string))
        }
    }
}

async fn endpoint_read_range(
    endpoint: &Endpoint,
    offset: u64,
    length: usize,
) -> Result<Vec<u8>, String> {
    match endpoint {
        Endpoint::Local(path) => {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let mut file = tokio::fs::File::open(path)
                .await
                .map_err(|error| error.to_string())?;
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|error| error.to_string())?;
            let mut buffer = vec![0u8; length];
            let read = file.read(&mut buffer).await.map_err(|e| e.to_string())?;
            buffer.truncate(read);
            Ok(buffer)
        }
        Endpoint::Machine { name, inner } => {
            let Some(connection) = crate::machine_link::live_connection(name) else {
                return Err(format!(
                    "Lost connection to {name}. The command may or may not have started."
                ));
            };
            let result =
                crate::machine_driver::read_file(&connection, inner, Some((offset, length as u64)))
                    .await
                    .map_err(|error| error.message)?;
            Ok(result.bytes)
        }
    }
}

async fn endpoint_write(endpoint: &Endpoint, bytes: &[u8]) -> Result<(), String> {
    match endpoint {
        Endpoint::Local(path) => tokio::fs::write(path, bytes)
            .await
            .map_err(|e| e.to_string()),
        Endpoint::Machine { name, inner } => {
            let Some(connection) = crate::machine_link::live_connection(name) else {
                return Err(format!(
                    "Lost connection to {name}. The command may or may not have started."
                ));
            };
            crate::machine_driver::write_file(&connection, inner, bytes, false)
                .await
                .map_err(|error| error.message)
        }
    }
}

async fn endpoint_append(endpoint: &Endpoint, bytes: &[u8]) -> Result<(), String> {
    match endpoint {
        Endpoint::Local(path) => {
            use tokio::io::AsyncWriteExt as _;
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .await
                .map_err(|e| e.to_string())?;
            file.write_all(bytes).await.map_err(|e| e.to_string())
        }
        Endpoint::Machine { name, inner } => {
            let Some(connection) = crate::machine_link::live_connection(name) else {
                return Err(format!(
                    "Lost connection to {name}. The command may or may not have started."
                ));
            };
            crate::machine_driver::write_file(&connection, inner, bytes, true)
                .await
                .map_err(|error| error.message)
        }
    }
}

async fn endpoint_remove(endpoint: &Endpoint) -> Result<(), String> {
    match endpoint {
        Endpoint::Local(path) => tokio::fs::remove_file(path)
            .await
            .map_err(|e| e.to_string()),
        Endpoint::Machine { name, inner } => {
            let reply =
                call_worker_fs_endpoint(name, json!({"call": "remove", "path": inner})).await?;
            if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err("remove failed".to_string())
            }
        }
    }
}

async fn endpoint_move(from: &Endpoint, to: &Endpoint) -> Result<(), String> {
    match (from, to) {
        (Endpoint::Local(a), Endpoint::Local(b)) => {
            tokio::fs::rename(a, b).await.map_err(|e| e.to_string())
        }
        (
            Endpoint::Machine {
                name,
                inner: from_inner,
            },
            Endpoint::Machine {
                name: target_name,
                inner: to_inner,
            },
        ) if name == target_name => {
            let reply = call_worker_fs_endpoint(
                name,
                json!({"call": "move", "from": from_inner, "to": to_inner}),
            )
            .await?;
            if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err(reply
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("move failed")
                    .to_string())
            }
        }
        _ => Err("cross-machine move must stream through the server".to_string()),
    }
}

fn endpoint_parent(endpoint: &Endpoint) -> Endpoint {
    match endpoint {
        Endpoint::Local(path) => Endpoint::Local(
            path.parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/")),
        ),
        Endpoint::Machine { name, inner } => {
            let parent = inner
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_else(|| "/".to_string());
            Endpoint::Machine {
                name: name.clone(),
                inner: if parent.is_empty() {
                    "/".to_string()
                } else {
                    parent
                },
            }
        }
    }
}

/// Upstream `relayCopy`: stream through this server via a sibling
/// temp file, atomically moved into place; temp removed on failure.
#[allow(clippy::result_large_err)]
async fn relay_copy(
    source: &Endpoint,
    target: &Endpoint,
    is_move: bool,
) -> Result<(), ToolOutcome> {
    let source_kind = endpoint_stat(source).await.map_err(ToolOutcome::err)?;
    match source_kind.as_deref() {
        Some("file") => {}
        Some(kind) => {
            return Err(ToolOutcome::err(format!(
                "Source {} is a {kind}, not a file.",
                source.resource()
            )));
        }
        None => {
            return Err(ToolOutcome::err(format!(
                "Source {} does not exist.",
                source.resource()
            )));
        }
    }
    let directory = endpoint_parent(target);
    let directory_kind = endpoint_stat(&directory).await.ok().flatten();
    if directory_kind.as_deref() != Some("directory") {
        return Err(ToolOutcome::err(format!(
            "Destination directory for {} does not exist.",
            target.resource()
        )));
    }
    let target_kind = endpoint_stat(target).await.ok().flatten();
    if target_kind.as_deref() == Some("directory") {
        return Err(ToolOutcome::err(format!(
            "Destination {} is a directory, not a file.",
            target.resource()
        )));
    }
    let temporary = sibling_temp(target);
    let mut offset: u64 = 0;
    let mut created = false;
    let mut moved = false;
    let result = async {
        loop {
            let chunk = endpoint_read_range(source, offset, 1024 * 1024).await?;
            if chunk.is_empty() {
                break;
            }
            if created {
                endpoint_append(&temporary, &chunk).await?;
            } else {
                endpoint_write(&temporary, &chunk).await?;
                created = true;
            }
            offset += chunk.len() as u64;
        }
        if !created {
            endpoint_write(&temporary, &[]).await?;
            created = true;
        }
        endpoint_move(&temporary, target).await?;
        moved = true;
        Ok::<(), String>(())
    }
    .await;
    if let Err(error) = result {
        if created && !moved {
            let _ = endpoint_remove(&temporary).await;
        }
        return Err(ToolOutcome::err(error));
    }
    if is_move {
        endpoint_remove(source).await.map_err(ToolOutcome::err)?;
    }
    Ok(())
}

fn sibling_temp(target: &Endpoint) -> Endpoint {
    match target {
        Endpoint::Local(path) => {
            let name = format!(".opencode-copy-{}.tmp", uuid::Uuid::new_v4());
            Endpoint::Local(path.with_file_name(name))
        }
        Endpoint::Machine { name, inner } => {
            let parent = inner
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
            Endpoint::Machine {
                name: name.clone(),
                inner: format!("{parent}/.opencode-copy-{}.tmp", uuid::Uuid::new_v4()),
            }
        }
    }
}

fn join_inner(base: &str, rel: &str) -> String {
    let base = base.trim_end_matches('/');
    if rel.starts_with('/') || base.is_empty() {
        rel.to_string()
    } else {
        format!("{base}/{rel}")
    }
}

/// Broker approval for external transfer endpoints (upstream
/// `access.authorizeExternal` + permission asserts collapsed into
/// the question surface; subagents auto-decline like ask_user).
async fn approve_transfer(ctx: &RunContext, source: &Endpoint, target: &Endpoint) -> bool {
    if matches!(source, Endpoint::Local(_)) && matches!(target, Endpoint::Local(_)) {
        return true;
    }
    if ctx.depth > 0 {
        return false;
    }
    let question = json!({
        "id": "machine-transfer",
        "question": format!(
            "Allow reading {} and writing {}?",
            source.resource(),
            target.resource()
        ),
        "options": ["Approve", "Deny"],
    });
    match ctx.questions.ask(&ctx.chat_id, vec![question], 180).await {
        Ok(answers) => answers.iter().any(|answer| {
            answer
                .get("selected")
                .and_then(Value::as_array)
                .is_some_and(|selected| {
                    selected.iter().any(|item| {
                        item.as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case("Approve"))
                    })
                })
        }),
        Err(_) => false,
    }
}

fn parse_forward_endpoint(args: &Value, key: &str) -> Result<(String, u16), String> {
    let endpoint = args
        .get(key)
        .ok_or_else(|| format!("{key}: Expected object"))?;
    let machine = endpoint
        .get("machine")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key}.machine: Expected string"))?;
    if !crate::machine_path::valid_machine_name(machine) {
        return Err(format!(
            "{key}.machine: Expected a machine name (lowercase letters, digits and hyphens, not \"local\"), got {machine:?}"
        ));
    }
    let port = endpoint
        .get("port")
        .and_then(Value::as_i64)
        .filter(|port| (1..=65535).contains(port))
        .ok_or_else(|| format!("{key}.port: Expected an integer between 1 and 65535"))?;
    Ok((machine.to_string(), port as u16))
}

/// Canonical permission assert for `machine_forward` (upstream
/// `permission.assert({ action: "machine_forward", resources, save })`).
async fn assert_machine_forward_permission(
    ctx: &RunContext,
    resource: &str,
) -> Option<ToolOutcome> {
    if let Some(asker) = &ctx.permission_asker {
        let input = stark_tools::PermissionAskInput {
            id: None,
            session_id: ctx.chat_id.clone(),
            agent: Some(ctx.scope.clone()),
            action: "machine_forward".to_string(),
            resources: vec![resource.to_string()],
            save: Some(vec![resource.to_string()]),
            metadata: None,
            source: None,
            unattended: None,
        };
        if stark_policy::auto_approve(ctx.store.harness_root()) {
            return match asker.assert_not_denied(input).await {
                Ok(()) => None,
                Err(stark_tools::PermissionAskError::Blocked { message, .. }) => {
                    Some(ToolOutcome::err(format!("[BLOCKED] {message}")))
                }
                Err(_) => Some(ToolOutcome::err(format!(
                    "[BLOCKED] machine_forward on {resource} was not approved."
                ))),
            };
        }
        return match asker.assert_permission(input, ctx.cancel.clone()).await {
            Ok(()) => None,
            Err(stark_tools::PermissionAskError::Blocked { message, .. }) => {
                Some(ToolOutcome::err(format!("[BLOCKED] {message}")))
            }
            Err(
                stark_tools::PermissionAskError::Declined
                | stark_tools::PermissionAskError::NotFound,
            ) => Some(ToolOutcome::err(format!(
                "[BLOCKED] machine_forward on {resource} was not approved."
            ))),
            Err(stark_tools::PermissionAskError::Corrected(feedback)) => {
                Some(ToolOutcome::err(feedback))
            }
            Err(_) => Some(ToolOutcome::err(format!(
                "[BLOCKED] machine_forward on {resource} was not approved."
            ))),
        };
    }
    if stark_policy::auto_approve(ctx.store.harness_root()) {
        return None;
    }
    if ctx.depth > 0 {
        return Some(ToolOutcome::err(format!(
            "[BLOCKED] Subagents run non-interactively; machine_forward on {resource} requires user approval."
        )));
    }
    let question = json!({
        "id": "permission-machine_forward",
        "header": "Permission",
        "question": format!("Allow this machine_forward?\n\n{resource}"),
        "options": ["Allow once", "Allow for session", "Deny"],
    });
    match ctx.questions.ask(&ctx.chat_id, vec![question], 300).await {
        Ok(answers) => {
            let allowed = answers.iter().any(|answer| {
                answer
                    .get("selected")
                    .and_then(Value::as_array)
                    .is_some_and(|selected| {
                        selected.iter().any(|item| {
                            item.as_str()
                                .is_some_and(|value| value.starts_with("Allow"))
                        })
                    })
            });
            if allowed {
                None
            } else {
                Some(ToolOutcome::err(format!(
                    "[BLOCKED] machine_forward on {resource} was not approved."
                )))
            }
        }
        Err(_) => Some(ToolOutcome::err(format!(
            "[BLOCKED] machine_forward on {resource} was not approved."
        ))),
    }
}

/// `machine.list` / `machine.copy` / `machine.move` dispatch.
pub async fn machine_tool(ctx: &RunContext, name: &str, args: &Value) -> ToolOutcome {
    match name {
        "machine_list" => {
            let records = ctx.store.machine_list().await.unwrap_or_default();
            let machines: Vec<Value> = records
                .iter()
                .map(|record| {
                    let incompatible = record
                        .incompatible_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str(text).ok());
                    let paired = !record.paired_keys().is_empty() || record.paired_key.is_some();
                    let status =
                        crate::machine_link::machine_status(&record.name, paired, incompatible);
                    json!({"id": record.name, "status": status})
                })
                .collect();
            ToolOutcome::ok(json!({"machines": machines}).to_string())
                .with_metadata(json!({"machines": machines}))
        }
        "machine_copy" | "machine_move" => {
            let is_move = name == "machine_move";
            let from_raw = args.get("from").and_then(Value::as_str).unwrap_or("");
            let to_raw = args.get("to").and_then(Value::as_str).unwrap_or("");
            let source = match resolve_endpoint(&ctx.store, ctx, from_raw).await {
                Ok(endpoint) => endpoint,
                Err(error) => return ToolOutcome::err(error),
            };
            let target = match resolve_endpoint(&ctx.store, ctx, to_raw).await {
                Ok(endpoint) => endpoint,
                Err(error) => return ToolOutcome::err(error),
            };
            if matches!(source, Endpoint::Local(_)) && matches!(target, Endpoint::Local(_)) {
                return ToolOutcome::err(
                    "At least one path must be on a machine, such as `gpu:~/file`.",
                );
            }
            if source.same_machine(&target) {
                return ToolOutcome::err(
                    "Source and destination must be on different machines (or one on this server); use the shell tool to copy or move files within one machine.",
                );
            }
            if !approve_transfer(ctx, &source, &target).await {
                return ToolOutcome::err("Permission denied: transfer not approved");
            }
            if let (
                Endpoint::Machine {
                    name: from_name,
                    inner: from_inner,
                },
                Endpoint::Machine {
                    name: to_name,
                    inner: to_inner,
                },
            ) = (&source, &target)
            {
                return match crate::machine_peer::copy(
                    &ctx.store, from_name, from_inner, to_name, to_inner,
                )
                .await
                {
                    Ok(()) => {
                        if is_move && let Err(error) = endpoint_remove(&source).await {
                            return ToolOutcome::err(error);
                        }
                        ToolOutcome::ok(format!(
                            "{} {} to {}.",
                            if is_move { "Moved" } else { "Copied" },
                            source.resource(),
                            target.resource()
                        ))
                        .with_metadata(json!({"from": source.resource(), "to": target.resource()}))
                    }
                    Err(error) => ToolOutcome::err(error.to_string()),
                };
            }
            match relay_copy(&source, &target, is_move).await {
                Ok(()) => ToolOutcome::ok(format!(
                    "{} {} to {}.",
                    if is_move { "Moved" } else { "Copied" },
                    source.resource(),
                    target.resource()
                ))
                .with_metadata(json!({"from": source.resource(), "to": target.resource()})),
                Err(outcome) => outcome,
            }
        }
        "machine_forward" => {
            let from = match parse_forward_endpoint(args, "from") {
                Ok(value) => value,
                Err(error) => {
                    return ToolOutcome::err_class(
                        stark_tools::ToolErrorClass::Args,
                        format!("Invalid tool input: {error}"),
                    );
                }
            };
            let to = match parse_forward_endpoint(args, "to") {
                Ok(value) => value,
                Err(error) => {
                    return ToolOutcome::err_class(
                        stark_tools::ToolErrorClass::Args,
                        format!("Invalid tool input: {error}"),
                    );
                }
            };
            let from_label = format!("{}:{}", from.0, from.1);
            let to_label = format!("{}:{}", to.0, to.1);
            let resource = format!("{from_label} {to_label}");
            if let Some(outcome) = assert_machine_forward_permission(ctx, &resource).await {
                return outcome;
            }
            match crate::machine_peer::forward(&ctx.store, &from.0, from.1, &to.0, to.1).await {
                Ok(id) => ToolOutcome::ok(format!("Forwarding {from_label} to {to_label} ({id})."))
                    .with_metadata(json!({"id": id})),
                Err(error) => ToolOutcome::err(error.to_string()),
            }
        }
        "machine_unforward" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err_class(
                    stark_tools::ToolErrorClass::Args,
                    "Invalid tool input: id: Expected string",
                );
            };
            let removed = crate::machine_peer::unforward(id).await;
            ToolOutcome::ok(json!({"removed": removed}).to_string())
                .with_metadata(json!({"removed": removed}))
        }
        _ => ToolOutcome::err(format!("unknown machine tool: {name}")),
    }
}

/// `cd` tool (upstream plugin/cd.ts): sets the session cwd override
/// validated against the target environment.
pub async fn cd_tool(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let path_value = args.get("path").cloned().unwrap_or(Value::Null);
    if path_value.is_null() {
        if let Err(error) = ctx.store.session_cwd_set(&ctx.chat_id, None).await {
            return ToolOutcome::err(format!(
                "Unable to change working directory to default: {error}"
            ));
        }
        return ToolOutcome::ok(
            "Reset working directory to the session default from the next step.",
        )
        .with_metadata(json!({"cwd": Value::Null, "environment": Value::Null}));
    }
    let trimmed = path_value.as_str().unwrap_or("").trim();
    if trimmed.is_empty() {
        return ToolOutcome::err("Working directory path must not be empty.");
    }
    // Resolve in the current cwd's environment: explicit machine
    // paths keep their machine; plain paths stay local to the
    // session cwd (or workspace).
    let current = ctx.store.session_cwd_get(&ctx.chat_id).await.ok().flatten();
    let parsed = match crate::machine_path::parse_machine_path(trimmed) {
        Ok(parsed) => parsed,
        Err(_) => {
            // Relative plain path resolves in the current cwd's
            // environment (upstream `access.resolve`).
            let base = current
                .as_ref()
                .and_then(|cwd| cwd.get("absolute"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if base.is_empty() {
                crate::machine_path::MachinePath::Local(ctx.workspace.join(trimmed))
            } else {
                match crate::machine_path::parse_machine_path(&base) {
                    Ok(crate::machine_path::MachinePath::Machine { name, inner }) => {
                        crate::machine_path::MachinePath::Machine {
                            name,
                            inner: join_inner(&inner, trimmed),
                        }
                    }
                    Ok(crate::machine_path::MachinePath::Local(dir)) => {
                        crate::machine_path::MachinePath::Local(dir.join(trimmed))
                    }
                    Ok(other) => other,
                    Err(_) => crate::machine_path::MachinePath::Local(ctx.workspace.join(trimmed)),
                }
            }
        }
    };
    match &parsed {
        crate::machine_path::MachinePath::Local(path) => {
            if !path.exists() {
                return ToolOutcome::err(format!("Working directory does not exist: {trimmed}"));
            }
            if !path.is_dir() {
                return ToolOutcome::err(format!(
                    "Working directory is not a directory: {trimmed}"
                ));
            }
            let absolute = path.to_string_lossy().replace('\\', "/");
            if let Err(error) = ctx
                .store
                .session_cwd_set(
                    &ctx.chat_id,
                    Some(&json!({"absolute": absolute.clone(), "environment": "local"})),
                )
                .await
            {
                return ToolOutcome::err(format!(
                    "Unable to change working directory to {trimmed}: {error}"
                ));
            }
            ToolOutcome::ok(format!(
                "Working directory set to {absolute} from the next step. Other tool calls in this step still use the previous working directory."
            ))
            .with_metadata(json!({"cwd": absolute, "environment": "local"}))
        }
        crate::machine_path::MachinePath::Machine { name, inner } => {
            let Some(_connection) = crate::machine_link::live_connection(name) else {
                return ToolOutcome::err(format!("Working directory does not exist: {trimmed}"));
            };
            let stat = call_worker_fs_endpoint(name, json!({"call": "stat", "path": inner}))
                .await
                .ok();
            let kind = stat.and_then(|reply| {
                (reply.get("ok").and_then(Value::as_bool) == Some(true))
                    .then(|| {
                        reply
                            .get("result")
                            .and_then(|r| r.get("type"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .flatten()
            });
            match kind.as_deref() {
                Some("directory") => {}
                Some(_) => {
                    return ToolOutcome::err(format!(
                        "Working directory is not a directory: {trimmed}"
                    ));
                }
                None => {
                    return ToolOutcome::err(format!(
                        "Working directory does not exist: {trimmed}"
                    ));
                }
            }
            // Upstream describe: `${environment.id}:${absolute}`.
            let formatted = format!("{name}:{inner}");
            if let Err(error) = ctx
                .store
                .session_cwd_set(
                    &ctx.chat_id,
                    Some(&json!({"absolute": formatted, "environment": name})),
                )
                .await
            {
                return ToolOutcome::err(format!(
                    "Unable to change working directory to {trimmed}: {error}"
                ));
            }
            ToolOutcome::ok(format!(
                "Working directory set to {formatted} from the next step. Other tool calls in this step still use the previous working directory."
            ))
            .with_metadata(json!({"cwd": formatted, "environment": name}))
        }
        crate::machine_path::MachinePath::Workspace { id, rel } => ToolOutcome::err(format!(
            "Working directory does not exist: {trimmed} (workspace sandbox '{id}' has no live environment: {rel})"
        )),
    }
}

/// Machine-classified workdir for the shell tool: explicit
/// `workdir` machine paths, or the session cwd when it names a
/// machine. Returns (machine, inner cwd).
pub fn machine_workdir(ctx: &ToolContext, args: &Value) -> Option<(String, String)> {
    let classify = |raw: &str| match crate::machine_path::parse_machine_path(raw) {
        Ok(crate::machine_path::MachinePath::Machine { name, inner }) => Some((name, inner)),
        _ => None,
    };
    if let Some(workdir) = args.get("workdir").and_then(Value::as_str) {
        return classify(workdir);
    }
    let cwd = ctx.current_dir();
    classify(&cwd.to_string_lossy())
}

/// Tool env for machine commands (session env overlay included;
/// secrets are injected by the worker-side executor, never sent).
fn machine_tool_env(ctx: &ToolContext) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "STARK_WORKSPACE".to_string(),
        ctx.workspace.to_string_lossy().to_string(),
    );
    env.insert("STARK_SESSION_ID".to_string(), ctx.chat_id.clone());
    env
}

/// Runs a command on a paired machine through the driver
/// (upstream environment spawner over `startProcess`): foreground
/// races completion/cancel/timeout like the local shell path;
/// background/timeout detach with a `<background-result>` notice.
pub async fn machine_shell(ctx: &RunContext, tools: &ToolContext, args: &Value) -> ToolOutcome {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    let Some((machine, inner_cwd)) = machine_workdir(tools, args) else {
        return ToolOutcome::err("not a machine workdir");
    };
    let background_arg = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || args
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let requested_timeout = args
        .get("timeout")
        .and_then(Value::as_i64)
        .or_else(|| args.get("timeoutMs").and_then(Value::as_i64));
    let stops = background_arg || tools.in_program;
    let timeout: i64 = if stops {
        requested_timeout.unwrap_or(0).max(0)
    } else {
        match requested_timeout {
            Some(value) if value > 0 => value,
            _ => 120_000,
        }
    };
    let timeout_backgrounds = !stops;
    let hello_shell = crate::machine_link::live_connection(&machine)
        .and_then(|connection| {
            connection
                .hello
                .get("shell")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "sh".to_string());
    let argv = vec![hello_shell, "-c".to_string(), command.to_string()];
    let env = machine_tool_env(tools);
    let started =
        match crate::machine_driver::start_process(&machine, argv, &inner_cwd, &env, false, None)
            .await
        {
            Ok(started) => started,
            Err(error) => {
                return ToolOutcome::err_class(
                    stark_tools::ToolErrorClass::Exec,
                    format!("Unable to execute command: {command}: {}", error.message),
                );
            }
        };
    let process_id = started.id.clone();
    let command_owned = command.to_string();
    let spawn_notify = |machine: String,
                        process_id: String,
                        hook: Option<stark_tools::BackgroundHook>| {
        let command = command_owned.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
            loop {
                if crate::machine_driver::process_state(&machine, &process_id).is_some() {
                    break;
                }
                if tokio::time::Instant::now() > deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if let Some(hook) = hook {
                let output = crate::machine_driver::process_output(&machine, &process_id, "all");
                let text = String::from_utf8_lossy(&output).to_string();
                hook(format!(
                    "<background-result kind=\"shell\" id=\"{process_id}\" state=\"completed\" command=\"{command}\">\n{text}\n</background-result>"
                ));
            }
            crate::machine_driver::release_process_force(&machine, &process_id).await;
        })
    };
    if background_arg {
        spawn_notify(
            machine.clone(),
            process_id.clone(),
            tools.background_hook.clone(),
        );
        let text = format!("Command moved to the background (shell ID: {process_id}).");
        return ToolOutcome::ok(format!(
            "{text}\n\n{}",
            "You will be notified automatically when the command finishes. The notification will include the command's output. Unless the user explicitly asks otherwise, DO NOT poll for completion, even if you need the final result to continue. Repeatedly sleeping and reading or searching the output file is polling, not useful work. You may read the current output if it lets you do useful work now, but do not repeatedly check it while waiting for the command to finish. Keep working on anything that does not depend on the result. If you have nothing else to do, end your response; you will be resumed automatically when the command finishes."
        ))
        .with_metadata(json!({
            "status": "running",
            "truncated": false,
            "shellID": process_id,
            "exitCode": Value::Null,
            "output": text,
            "background": true,
        }));
    }
    enum Settled {
        Done,
        TimedOut,
        Cancelled,
    }
    let outcome = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Settled::Cancelled,
        done = async {
            if timeout_backgrounds && timeout > 0 {
                tokio::select! {
                    biased;
                    _ = crate::machine_driver::wait_exit(&machine, &process_id) => Settled::Done,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(timeout as u64)) => Settled::TimedOut,
                }
            } else {
                crate::machine_driver::wait_exit(&machine, &process_id).await;
                Settled::Done
            }
        } => done,
    };
    match outcome {
        Settled::Cancelled => {
            let _ = crate::machine_driver::kill_process(
                &machine,
                &process_id,
                "SIGKILL",
                Some(std::time::Duration::from_secs(3)),
            )
            .await;
            let output = crate::machine_driver::process_output(&machine, &process_id, "all");
            let text = String::from_utf8_lossy(&output).to_string();
            crate::machine_driver::release_process_force(&machine, &process_id).await;
            ToolOutcome::err_class(
                stark_tools::ToolErrorClass::Cancelled,
                format!("{text}\n\n[INTERRUPTED]"),
            )
            .with_metadata(json!({"interrupted": true, "shellID": process_id}))
        }
        Settled::TimedOut => {
            spawn_notify(
                machine.clone(),
                process_id.clone(),
                tools.background_hook.clone(),
            );
            let mut text = format!("Command moved to the background (shell ID: {process_id}).");
            text.push_str(&format!(
                "\n\nThe command did not finish within its timeout of {} seconds and was moved to the background. Do not start another copy while it is running.",
                timeout / 1_000
            ));
            ToolOutcome::ok(format!(
                "{text}\n\n{}",
                "You will be notified automatically when the command finishes. The notification will include the command's output. Unless the user explicitly asks otherwise, DO NOT poll for completion, even if you need the final result to continue. Repeatedly sleeping and reading or searching the output file is polling, not useful work. You may read the current output if it lets you do useful work now, but do not repeatedly check it while waiting for the command to finish. Keep working on anything that does not depend on the result. If you have nothing else to do, end your response; you will be resumed automatically when the command finishes."
            ))
            .with_metadata(json!({
                "status": "running",
                "truncated": false,
                "shellID": process_id,
                "exitCode": Value::Null,
                "output": text,
            }))
        }
        Settled::Done => {
            let exit =
                crate::machine_driver::process_state(&machine, &process_id).unwrap_or(Value::Null);
            let output = crate::machine_driver::process_output(&machine, &process_id, "all");
            let text = String::from_utf8_lossy(&output).to_string();
            let code = exit.get("code").and_then(Value::as_i64);
            let signal = exit.get("signal").and_then(Value::as_str);
            crate::machine_driver::release_process_force(&machine, &process_id).await;
            let mut outcome = if code == Some(0) || (code.is_none() && signal.is_none()) {
                ToolOutcome::ok(text.clone())
            } else {
                ToolOutcome::err(text.clone())
            };
            outcome = outcome.with_metadata(json!({
                "status": if code == Some(0) { "completed" } else { "failed" },
                "truncated": false,
                "shellID": process_id,
                "exitCode": code.map(Value::from).unwrap_or(Value::Null),
                "signal": signal.map(Value::from).unwrap_or(Value::Null),
                "output": text,
            }));
            outcome
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_link::{MachineConnection, register_connection, unregister_connection};
    use stark_providers::ProviderConfig;
    use stark_store::ChatStore;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    struct TestAsker {
        calls: Arc<Mutex<Vec<stark_tools::PermissionAskInput>>>,
        allow: bool,
    }

    impl stark_tools::PermissionAsker for TestAsker {
        fn assert_permission<'a>(
            &'a self,
            input: stark_tools::PermissionAskInput,
            _cancel: CancellationToken,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<(), stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            self.calls.lock().unwrap().push(input);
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
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<(), stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            self.calls.lock().unwrap().push(input);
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
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<bool, stark_tools::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(false) })
        }
    }

    async fn ctx_for(root: &std::path::Path) -> RunContext {
        let store = ChatStore::open(root).await.unwrap();
        let provider = stark_providers::Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        let (tx, _rx) = broadcast::channel(8);
        RunContext {
            group: None,
            chat_id: "machine-tool-test".to_string(),
            workspace_id: "ws-harness".to_string(),
            workspace: root.to_path_buf(),
            role: None,
            scope: "build".to_string(),
            depth: 0,
            file_access: crate::FileAccess::Write,
            model: "mock".to_string(),
            temperature: 0.0,
            images: Vec::new(),
            provider,
            store,
            questions: Arc::new(stark_tools::QuestionBroker::new()),
            tx,
            latest: Arc::new(Mutex::new(None)),
            steering: Arc::new(Mutex::new(VecDeque::new())),
            follow_up: Arc::new(Mutex::new(VecDeque::new())),
            checkpoint: None,
            cancel: CancellationToken::new(),
            config: None,
            on_job_done: None,
            permission_asker: None,
        }
    }

    async fn put_machine(store: &ChatStore, name: &str, key: &str) {
        store
            .machine_put(&stark_store::MachineRecord {
                name: name.to_string(),
                reach_json: "[]".to_string(),
                join_token_hash: String::new(),
                join_expires_ms: 0,
                paired_key: Some(key.to_string()),
                paired_keys_json: json!([key]).to_string(),
                incompatible_json: None,
                invite_replace: false,
                has_key: false,
                created_at: 0,
                updated_at: 0,
            })
            .await
            .unwrap();
        crate::machine_peer::note_machine_added(name);
    }

    struct FakePeer {
        connection: Arc<MachineConnection>,
        received: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    fn fake_peer(machine: &str, key: &str) -> FakePeer {
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_task = received.clone();
        let machine_owned = machine.to_string();
        let task = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let ty = message["type"].as_str().unwrap_or("").to_string();
                if ty.starts_with("peer-") {
                    received_task.lock().unwrap().push(ty);
                    let req = message["req"].as_i64().unwrap_or(0);
                    crate::machine_driver::handle_worker_message(
                        &machine_owned,
                        &json!({"type": "peer", "req": req, "ok": true}),
                    );
                }
            }
        });
        let abort = task.abort_handle();
        let connection = Arc::new(MachineConnection {
            machine: machine.to_string(),
            hello: json!({
                "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
                "home": "/home/worker", "instance": "i", "processes": [],
            }),
            key_b64: key.to_string(),
            outbox: tx,
            abort,
            mux: None,
            links: Default::default(),
            describe: None,
        });
        register_connection(connection.clone());
        FakePeer {
            connection,
            received,
            task,
        }
    }

    fn drop_peer(peer: FakePeer) {
        unregister_connection(&peer.connection.machine, &peer.connection.key_b64);
        crate::machine_driver::on_disconnect(&peer.connection.machine);
        peer.task.abort();
    }

    #[test]
    fn endpoint_parent_and_temp() {
        let endpoint = Endpoint::Machine {
            name: "gpu".to_string(),
            inner: "/work/data.bin".to_string(),
        };
        assert_eq!(endpoint.resource(), "gpu:/work/data.bin");
        match endpoint_parent(&endpoint) {
            Endpoint::Machine { inner, .. } => assert_eq!(inner, "/work"),
            _ => panic!("parent kind"),
        }
        assert!(matches!(sibling_temp(&endpoint), Endpoint::Machine { .. }));
    }

    #[tokio::test]
    async fn forward_tool_checks_input_before_permission() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx_for(dir.path()).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        ctx.permission_asker = Some(Arc::new(TestAsker {
            calls: calls.clone(),
            allow: true,
        }));
        for bad in [
            json!({"from": {"machine": "*", "port": 3000}, "to": {"machine": "gpu", "port": 8000}}),
            json!({"from": {"machine": "pro", "port": 3000}, "to": {"machine": "*", "port": 8000}}),
            json!({"from": {"machine": "local", "port": 3000}, "to": {"machine": "gpu", "port": 8000}}),
        ] {
            let outcome = machine_tool(&ctx, "machine_forward", &bad).await;
            assert!(outcome.is_error, "{outcome:?}");
            assert!(outcome.content.contains("machine:"), "{}", outcome.content);
        }
        let bad_port = machine_tool(
            &ctx,
            "machine_forward",
            &json!({"from": {"machine": "pro", "port": 0}, "to": {"machine": "gpu", "port": 8000}}),
        )
        .await;
        assert!(bad_port.is_error, "{bad_port:?}");
        assert!(bad_port.content.contains("port:"), "{}", bad_port.content);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn forward_tool_denied_permission_does_not_touch_peers() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx_for(dir.path()).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        ctx.permission_asker = Some(Arc::new(TestAsker {
            calls: calls.clone(),
            allow: false,
        }));
        put_machine(&ctx.store, "gpu-denied", "a2V5LWRlbmllZA").await;
        put_machine(&ctx.store, "pro-denied", "a2V5LWRlbmllZA").await;
        let outcome = machine_tool(
            &ctx,
            "machine_forward",
            &json!({
                "from": {"machine": "gpu-denied", "port": 3000},
                "to": {"machine": "pro-denied", "port": 8000}
            }),
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome.content.contains(
                "[BLOCKED] machine_forward on gpu-denied:3000 pro-denied:8000 was not approved."
            ),
            "{}",
            outcome.content
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
        let missing = machine_tool(&ctx, "machine_unforward", &json!({})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("id:"), "{}", missing.content);
    }

    #[tokio::test]
    async fn forward_and_unforward_tools_drive_peer_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx_for(dir.path()).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        ctx.permission_asker = Some(Arc::new(TestAsker {
            calls: calls.clone(),
            allow: true,
        }));
        put_machine(&ctx.store, "gpu-tool", "a2V5LWdwdQ").await;
        put_machine(&ctx.store, "pro-tool", "a2V5LXBybw").await;
        let gpu = fake_peer("gpu-tool", "a2V5LWdwdQ");
        let pro = fake_peer("pro-tool", "a2V5LXBybw");
        let outcome = machine_tool(
            &ctx,
            "machine_forward",
            &json!({
                "from": {"machine": "pro-tool", "port": 3000},
                "to": {"machine": "gpu-tool", "port": 8000}
            }),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let id = outcome.metadata.as_ref().unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            outcome.content,
            format!("Forwarding pro-tool:3000 to gpu-tool:8000 ({id}).")
        );
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].action, "machine_forward");
            assert_eq!(calls[0].resources, vec!["pro-tool:3000 gpu-tool:8000"]);
            assert_eq!(
                calls[0].save,
                Some(vec!["pro-tool:3000 gpu-tool:8000".to_string()])
            );
        }
        assert!(
            gpu.received
                .lock()
                .unwrap()
                .iter()
                .any(|ty| ty == "peer-allow")
        );
        assert!(
            pro.received
                .lock()
                .unwrap()
                .iter()
                .any(|ty| ty == "peer-forward")
        );
        let unforwarded = machine_tool(&ctx, "machine_unforward", &json!({"id": id})).await;
        assert!(!unforwarded.is_error, "{}", unforwarded.content);
        assert_eq!(unforwarded.content, "{\"removed\":true}");
        assert_eq!(unforwarded.metadata.as_ref().unwrap()["removed"], true);
        for peer in [&gpu, &pro] {
            assert!(
                peer.received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|ty| ty == "peer-revoke")
            );
        }
        let again = machine_tool(&ctx, "machine_unforward", &json!({"id": id})).await;
        assert_eq!(again.content, "{\"removed\":false}");
        drop_peer(gpu);
        drop_peer(pro);
    }
}
