//! Detached shell daemon (`stark-server shell-daemon`).
//!
//! Mirrors upstream's process daemon: shell commands run in a separate
//! process so they outlive a planned server restart; the next server
//! takes them back by shell ID (records + output files already live in
//! the harness). Transport is loopback HTTP with a per-install token
//! file (`.deep_agents/shell/daemon.json`), instead of upstream's pipe
//! transport.
//! DIVERGES FROM vendor/opencode (packages/core/src/persistent-pty):
//! loopback HTTP + token file instead of the daemon pipe protocol.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use stark_tools::shell::{CreateShellInput, DAEMON_LOST, ShellError, ShellManager};

#[derive(Clone)]
struct DaemonState {
    manager: Arc<ShellManager>,
    token: String,
}

fn error_response(error: ShellError) -> (StatusCode, Json<Value>) {
    match error {
        ShellError::NotFound(id) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Shell command not found: {id}")})),
        ),
        other => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": other.to_string()})),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct DaemonCreate {
    command: String,
    cwd: String,
    #[serde(default)]
    timeout_ms: i64,
    #[serde(default)]
    shell_program: Option<String>,
    #[serde(default)]
    compat: bool,
    #[serde(default)]
    env_extra: Vec<(String, String)>,
    #[serde(default)]
    metadata: Value,
    #[serde(default)]
    tool_call: Option<Value>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    retain: bool,
}

#[derive(Debug, Deserialize)]
struct StopBody {
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct TimeoutBody {
    #[serde(default)]
    duration_ms: i64,
}

#[derive(Debug, Deserialize)]
struct OutputQuery {
    #[serde(default)]
    cursor: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ToolCallQuery {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    call_id: String,
}

async fn health() -> Json<Value> {
    Json(json!({"ok": true}))
}

async fn create(
    State(state): State<DaemonState>,
    Json(input): Json<DaemonCreate>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let record = state
        .manager
        .create(CreateShellInput {
            command: input.command,
            cwd: PathBuf::from(input.cwd),
            timeout_ms: input.timeout_ms,
            shell_program: input.shell_program,
            compat: input.compat,
            env_extra: input.env_extra,
            metadata: if input.metadata.is_null() {
                json!({})
            } else {
                input.metadata
            },
            tool_call: input.tool_call,
            session_id: input.session_id,
            call_id: input.call_id,
            retain: input.retain,
        })
        .await
        .map_err(error_response)?;
    Ok(Json(record.to_info_json()))
}

async fn list(State(state): State<DaemonState>) -> Json<Value> {
    match state.manager.list().await {
        Ok(infos) => Json(json!(
            infos
                .iter()
                .map(|info| info.to_info_json())
                .collect::<Vec<_>>()
        )),
        Err(_) => Json(json!([])),
    }
}

async fn get_shell(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(
        state
            .manager
            .get(&id)
            .await
            .map_err(error_response)?
            .to_info_json(),
    ))
}

async fn by_tool_call(
    State(state): State<DaemonState>,
    Query(query): Query<ToolCallQuery>,
) -> Json<Value> {
    match state
        .manager
        .by_tool_call(&query.session_id, &query.call_id)
        .await
    {
        Ok(Some(record)) => Json(record.to_info_json()),
        _ => Json(Value::Null),
    }
}

async fn output(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<OutputQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let out = state
        .manager
        .output(&id, query.cursor.unwrap_or(0), query.limit.unwrap_or(65536))
        .await
        .map_err(error_response)?;
    Ok(Json(out.to_json()))
}

async fn stop(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<StopBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let reason = if body.reason == "timeout" {
        "timeout"
    } else {
        "killed"
    };
    Ok(Json(
        state
            .manager
            .stop(&id, reason)
            .await
            .map_err(error_response)?
            .to_info_json(),
    ))
}

async fn timeout(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<TimeoutBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(
        state
            .manager
            .timeout(&id, body.duration_ms)
            .await
            .map_err(error_response)?
            .to_info_json(),
    ))
}

async fn release(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state.manager.release(&id).await.map_err(error_response)?;
    Ok(Json(json!({"ok": true})))
}

async fn remove(
    State(state): State<DaemonState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state.manager.remove(&id).await.map_err(error_response)?;
    Ok(Json(json!({"ok": true})))
}

async fn require_token(
    State(state): State<DaemonState>,
    request: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get("x-stark-shell-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if presented != state.token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    next.run(request).await
}

use axum::response::IntoResponse;

/// Runs the daemon server loop. Called from `stark-server shell-daemon`.
pub async fn run() -> anyhow::Result<()> {
    let harness_root = harness_root_from_env()?;
    let token = std::env::var("STARK_SHELL_DAEMON_TOKEN")
        .map_err(|_| anyhow::anyhow!("STARK_SHELL_DAEMON_TOKEN is not set"))?;
    let manager = ShellManager::local_with_lost(&harness_root, DAEMON_LOST).await;
    let state = DaemonState {
        manager,
        token: token.clone(),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/shells", post(create).get(list))
        .route("/shells/by-tool-call", get(by_tool_call))
        .route("/shells/{id}", get(get_shell).delete(remove))
        .route("/shells/{id}/output", get(output))
        .route("/shells/{id}/stop", post(stop))
        .route("/shells/{id}/timeout", post(timeout))
        .route("/shells/{id}/release", post(release))
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let dir = harness_root.join(".deep_agents").join("shell");
    tokio::fs::create_dir_all(&dir).await?;
    let body = json!({
        "port": port,
        "token": token,
        "pid": std::process::id(),
    });
    let temp = dir.join("daemon.json.tmp");
    tokio::fs::write(&temp, format!("{body}\n")).await?;
    tokio::fs::rename(&temp, dir.join("daemon.json")).await?;
    tracing::info!("shell daemon listening on 127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}

fn harness_root_from_env() -> anyhow::Result<PathBuf> {
    match std::env::var("STARK_HARNESS_ROOT") {
        Ok(raw) if !raw.trim().is_empty() => Ok(PathBuf::from(raw.trim())),
        _ => Err(anyhow::anyhow!("STARK_HARNESS_ROOT is not set")),
    }
}

/// Spawns the daemon if none is alive for this harness. Best-effort: on
/// any failure the server falls back to the in-process manager.
pub async fn ensure(harness_root: &Path) {
    if std::env::var("STARK_SHELL_DAEMON").ok().as_deref() == Some("0") {
        return;
    }
    if stark_tools::shell::DaemonClient::from_file(harness_root)
        .await
        .is_some()
    {
        return;
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(_) => return,
    };
    let log_path = harness_root
        .join(".deep_agents")
        .join("shell")
        .join("daemon.log");
    if let Some(parent) = log_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path);
    let Ok(log) = log else { return };
    let Ok(log_err) = log.try_clone() else { return };
    let mut command = std::process::Command::new(exe);
    command
        .arg("shell-daemon")
        .env("STARK_HARNESS_ROOT", harness_root)
        .env("STARK_SHELL_DAEMON_TOKEN", &token)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS so the daemon outlives the server (and its
        // console) like upstream's process daemon.
        command.creation_flags(0x0000_0008);
    }
    if command.spawn().is_err() {
        return;
    }
    for _ in 0..50 {
        if stark_tools::shell::DaemonClient::from_file(harness_root)
            .await
            .is_some()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    tracing::warn!("shell daemon did not come up; using in-process shell manager");
}
