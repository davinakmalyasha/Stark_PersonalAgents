//! Project + worktree routes — ports of upstream
//! `packages/core/src/project.ts` (list/update), `worktree.ts`
//! (list/create/remove/refresh), and `plugin/vcs/git.ts` strategy.
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/worktree.ts):
//! only the git strategy exists (no plugin strategies), the saved
//! inventory lives in `.deep_agents/worktree-inventory.json`
//! instead of the project database, the default worktree parent is
//! `.deep_agents/worktree/<id6>` instead of the global data dir and
//! a configured `worktree.directory` is ignored, project archival
//! is not sweep-driven (no automatic archive when directories
//! vanish), `time.active` is derived from the latest chat activity
//! instead of throttled `project.activate` calls, discovered
//! `icon.url` (project/icon.ts) is not computed, `Info.vcs` is
//! recomputed from filesystem markers per request instead of the
//! resolve-time stored type, inventory rows are seeded lazily at
//! list/create instead of at project resolve, and project identity
//! is Stark's per-folder workspace id (upstream deterministic
//! directory/remote ids merge clones into one project).

use super::*;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct InventoryRow {
    directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    strategy: Option<String>,
    created_at: i64,
}

fn inventory_path(state: &ServerState) -> PathBuf {
    state
        .harness_root
        .join(".deep_agents")
        .join("worktree-inventory.json")
}

/// Loads the inventory file. A missing file is an empty inventory;
/// an unreadable or corrupt file is an error (never silently
/// treated as empty, which would destroy every row on next save).
fn inventory_load(state: &ServerState) -> Result<BTreeMap<String, Vec<InventoryRow>>, String> {
    let text = match std::fs::read_to_string(inventory_path(state)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(format!("failed to read worktree inventory: {error}")),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("worktree inventory is corrupt: {error}"))?;
    let projects = value.get("projects").cloned().unwrap_or(Value::Null);
    serde_json::from_value(projects)
        .map_err(|error| format!("worktree inventory is corrupt: {error}"))
}

fn internal_error(message: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": message})),
    )
        .into_response()
}

fn inventory_save(
    state: &ServerState,
    inventory: &BTreeMap<String, Vec<InventoryRow>>,
) -> Result<(), String> {
    let path = inventory_path(state);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text =
        serde_json::to_string_pretty(&json!({"projects": inventory})).map_err(|e| e.to_string())?;
    if path.is_file() {
        let _ = std::fs::copy(&path, path.with_extension("json.bak"));
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, &path).map_err(|e| e.to_string())
}

fn inventory_rows(state: &ServerState, project_id: &str) -> Result<Vec<InventoryRow>, String> {
    let mut rows = inventory_load(state)?
        .get(project_id)
        .cloned()
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.directory.cmp(&b.directory))
    });
    Ok(rows)
}

/// Upserts a row (upstream `ops.create`): returns whether a row was
/// written. `replace` overwrites strategy; otherwise only unowned
/// rows are claimed (discovery rules), and strategy-less writes
/// never overwrite.
fn inventory_upsert(
    state: &ServerState,
    project_id: &str,
    directory: &str,
    strategy: Option<&str>,
    replace: bool,
) -> Result<bool, String> {
    let mut inventory = inventory_load(state)?;
    let rows = inventory.entry(project_id.to_string()).or_default();
    if let Some(row) = rows.iter_mut().find(|row| row.directory == directory) {
        let allowed = if replace {
            true
        } else if strategy.is_some() {
            row.strategy.is_none()
        } else {
            false
        };
        if allowed {
            // Upstream's conflict update sets only `strategy`;
            // `time_created` (list ordering) is preserved on claims.
            row.strategy = strategy.map(str::to_string);
            inventory_save(state, &inventory)?;
            return Ok(true);
        }
        return Ok(false);
    }
    rows.push(InventoryRow {
        directory: directory.to_string(),
        strategy: strategy.map(str::to_string),
        created_at: chrono::Utc::now().timestamp_millis(),
    });
    inventory_save(state, &inventory)?;
    Ok(true)
}

fn inventory_remove(
    state: &ServerState,
    project_id: &str,
    directory: &str,
) -> Result<bool, String> {
    let mut inventory = inventory_load(state)?;
    let Some(rows) = inventory.get_mut(project_id) else {
        return Ok(false);
    };
    let before = rows.len();
    rows.retain(|row| row.directory != directory);
    if rows.len() == before {
        return Ok(false);
    }
    inventory_save(state, &inventory)?;
    Ok(true)
}

fn publish_worktree_updated(state: &ServerState, project_id: &str) {
    state.event_feed.publish(&ServerEvent::new(
        "worktree.updated",
        json!({"projectID": project_id}),
    ));
}

fn slash(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    // Strip Windows verbatim prefixes canonicalize() adds; upstream
    // paths are plain drive form.
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = text.strip_prefix("//?/") {
        rest.to_string()
    } else {
        text
    }
}

/// Upstream `InvalidRequestError` wire shape (protocol errors.ts).
pub(crate) fn invalid_request(message: &str, field: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "_tag": "InvalidRequestError",
            "message": message,
            "field": field,
        })),
    )
        .into_response()
}

fn required_string(request: &Value, field: &str) -> Result<String, Box<Response>> {
    match request.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Box::new(invalid_request(
            &format!("{field} must be a string"),
            field,
        ))),
        None => Err(Box::new(invalid_request(
            &format!("{field} is required"),
            field,
        ))),
    }
}

fn optional_string(request: &Value, field: &str) -> Result<Option<String>, Box<Response>> {
    match request.get(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Box::new(invalid_request(
            &format!("{field} must be a string"),
            field,
        ))),
    }
}

fn canonical_dir(path: &std::path::Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    resolved.is_dir().then_some(resolved)
}

fn millis_of(text: Option<&str>) -> i64 {
    text.and_then(stark_store::parse_schedule_time)
        .map(|time| time.timestamp_millis())
        .unwrap_or(0)
}

fn project_info(
    _state: &ServerState,
    record: &stark_store::WorkspaceRecord,
    chat_updated: &str,
) -> Value {
    let added = millis_of(Some(record.added_at.as_str()));
    let chat_ms = millis_of(Some(chat_updated));
    // Upstream `time_updated` moves only on metadata edits (update /
    // resolve), never on activity; creation stamps all three equal.
    let updated_ms = millis_of(record.updated_at.as_deref());
    let updated = if updated_ms == 0 { added } else { updated_ms };
    let active = if chat_ms == 0 { added } else { chat_ms };
    let mut info = json!({
        "id": record.id,
        "canonical": record.path,
        "time": {
            "created": added,
            "updated": updated,
            "active": active,
        },
        // Upstream's stored `sandboxes` column is never populated in
        // the current rev (inserted as [] and never written again).
        "sandboxes": [],
    });
    if let Some(vcs) = vcs_type_of(&record.path) {
        info["vcs"] = json!(vcs);
    }
    if !record.name.is_empty() {
        info["name"] = json!(record.name);
    }
    if record.icon_url_override.is_some() || record.icon_color.is_some() {
        let mut icon = json!({});
        if let Some(override_) = &record.icon_url_override {
            icon["override"] = json!(override_);
        }
        if let Some(color) = &record.icon_color {
            icon["color"] = json!(color);
        }
        info["icon"] = icon;
    }
    if let Some(start) = &record.commands_start {
        info["commands"] = json!({"start": start});
    }
    if let Some(archived) = &record.archived_at {
        info["time"]["archived"] = json!(millis_of(Some(archived)));
    }
    info
}

fn vcs_type_of(canonical: &str) -> Option<&'static str> {
    let mut current: Option<&std::path::Path> = Some(std::path::Path::new(canonical));
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some("git");
        }
        if dir.join(".hg").exists() {
            return Some("hg");
        }
        current = dir.parent();
    }
    None
}

fn project_not_found(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "ProjectNotFoundError",
            "projectID": id,
            "message": format!("Project not found: {id}"),
        })),
    )
        .into_response()
}

/// `GET /api/project` (upstream `project.list`): bare array, active
/// desc then id asc; archived excluded unless `?archived=true`.
pub(crate) async fn project_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // Upstream query schema accepts only "true"/"false".
    let include_archived = match query.get("archived").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return invalid_request("archived must be true or false", "archived");
        }
    };
    let mut rows: Vec<(i64, Value)> = Vec::new();
    for record in state.registry.list() {
        if stark_store::is_scratch_workspace_id(&record.id) {
            continue;
        }
        if !include_archived
            && record
                .archived_at
                .as_deref()
                .is_some_and(|text| !text.is_empty())
        {
            continue;
        }
        let (_count, chat_updated) = state.store.chat_stats(&record.id).await;
        let chat_ms = millis_of(Some(&chat_updated));
        let active = if chat_ms == 0 {
            millis_of(Some(record.added_at.as_str()))
        } else {
            chat_ms
        };
        let info = project_info(&state, &record, &chat_updated);
        rows.push((active, info));
    }
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            a.1["id"]
                .as_str()
                .unwrap_or_default()
                .cmp(b.1["id"].as_str().unwrap_or_default())
        })
    });
    Json(json!(
        rows.into_iter().map(|(_, info)| info).collect::<Vec<_>>()
    ))
    .into_response()
}

/// `PATCH /api/project/:projectID` (upstream `project.update`).
pub(crate) async fn project_update_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if stark_store::is_scratch_workspace_id(&project_id) {
        return project_not_found(&project_id);
    }
    let canonical = match request.get("canonical") {
        None => None,
        Some(Value::String(text)) => {
            if !std::path::Path::new(text).is_absolute() {
                return invalid_request("canonical must be an absolute path", "canonical");
            }
            Some(text.clone())
        }
        Some(_) => {
            return invalid_request("canonical must be a string", "canonical");
        }
    };
    let name = match request.get("name") {
        None => None,
        Some(Value::String(text)) => Some(Some(text.as_str())),
        Some(_) => return invalid_request("name must be a string", "name"),
    };
    if let Some(icon) = request.get("icon") {
        if !icon.is_object() {
            return invalid_request("icon must be an object", "icon");
        }
        // url is in the schema but ignored by upstream update.
        if let Some(url) = icon.get("url")
            && !matches!(url, Value::String(_))
        {
            return invalid_request("icon.url must be a string", "icon.url");
        }
    }
    let icon_override = match request.get("icon").and_then(|icon| icon.get("override")) {
        None => None,
        Some(Value::String(text)) => Some(Some(text.as_str())),
        Some(_) => {
            return invalid_request("icon.override must be a string", "icon.override");
        }
    };
    let icon_color = match request.get("icon") {
        None => None,
        Some(icon) => match icon.get("color") {
            None => None,
            Some(Value::String(text)) => Some(Some(text.as_str())),
            Some(_) => {
                return invalid_request("icon.color must be a string", "icon.color");
            }
        },
    };
    let commands_start = match request.get("commands") {
        None => None,
        Some(Value::Object(_)) => match request.get("commands").and_then(|c| c.get("start")) {
            None => None,
            Some(Value::String(text)) => Some(Some(text.as_str())),
            Some(_) => {
                return invalid_request("commands.start must be a string", "commands.start");
            }
        },
        Some(_) => return invalid_request("commands must be an object", "commands"),
    };
    match state.registry.update_project(
        &project_id,
        canonical.as_deref(),
        name,
        icon_override,
        icon_color,
        commands_start,
    ) {
        Ok(Some(record)) => {
            let (_count, chat_updated) = state.store.chat_stats(&record.id).await;
            let info = project_info(&state, &record, &chat_updated);
            state
                .event_feed
                .publish(&ServerEvent::new("project.updated", info.clone()));
            Json(info).into_response()
        }
        Ok(None) => project_not_found(&project_id),
        Err(error) => internal_error(format!("failed to update project: {error}")),
    }
}

// ---------------------------------------------------------------------------
// Worktrees

fn worktree_error(message: String, force_required: Option<bool>) -> Response {
    let mut data = json!({"message": message});
    if let Some(force_required) = force_required {
        data["forceRequired"] = json!(force_required);
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "WorktreeError", "name": "WorktreeError", "data": data})),
    )
        .into_response()
}

fn run_git_plain(args: &[&str], cwd: &std::path::Path) -> (i32, String, String) {
    // Shared hardened git invocation (`$GIT`, `-c core.longpaths=...`
    // etc.) with vcs.rs; stderr is kept here because worktree error
    // messages surface it upstream.
    match std::process::Command::new(crate::vcs::git_executable())
        .args(crate::vcs::GIT_CFG)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(error) => (-1, String::new(), error.to_string()),
    }
}

fn git_discover(directory: &std::path::Path) -> Option<PathBuf> {
    let (code, out, _) = run_git_plain(&["rev-parse", "--show-toplevel"], directory);
    if code != 0 {
        return None;
    }
    let root = PathBuf::from(out.trim());
    root.is_dir().then_some(root)
}

/// Main worktree root for a checkout (linked worktrees resolve to
/// the main tree via the common dir), mirroring upstream
/// `Repository.worktree` from `discover`.
fn git_main_root(directory: &std::path::Path) -> Option<PathBuf> {
    let (code, out, _) = run_git_plain(&["rev-parse", "--git-common-dir"], directory);
    if code != 0 {
        return None;
    }
    let common = PathBuf::from(out.trim());
    let absolute = if common.is_absolute() {
        common
    } else {
        directory.join(common)
    };
    let absolute = std::fs::canonicalize(&absolute).ok()?;
    absolute.parent().map(std::path::Path::to_path_buf)
}

fn project_record(state: &ServerState, project_id: &str) -> Option<stark_store::WorkspaceRecord> {
    state.registry.get(project_id)
}

/// `GET /api/worktree?projectID=` (upstream `worktree.list`): saved
/// inventory rows, newest first.
pub(crate) async fn worktree_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(project_id) = query.get("projectID") else {
        return invalid_request("projectID is required", "projectID");
    };
    let Some(record) = project_record(&state, project_id) else {
        return project_not_found(project_id);
    };
    // Lazy equivalent of upstream resolve-seeding: a git project's
    // canonical (main) checkout row exists once the project is used.
    let canonical_project = PathBuf::from(&record.path);
    if canonical_project.is_dir()
        && let Some(main) =
            git_main_root(&canonical_project).or_else(|| git_discover(&canonical_project))
        && let Err(error) = inventory_upsert(&state, project_id, &slash(&main), None, false)
    {
        return internal_error(error);
    }
    let rows: Vec<Value> = match inventory_rows(&state, project_id) {
        Ok(rows) => rows,
        Err(error) => return internal_error(error),
    }
    .iter()
    .map(|row| {
        let mut entry = json!({"directory": row.directory});
        if let Some(strategy) = &row.strategy {
            entry["strategy"] = json!(strategy);
        }
        entry
    })
    .collect();
    Json(json!(rows)).into_response()
}

/// Port of upstream `Slug.create` (core/src/util/slug.ts): a random
/// adjective-noun pair names worktrees created without `name`.
fn slug_name() -> String {
    const ADJECTIVES: [&str; 28] = [
        "brave", "calm", "clever", "cosmic", "crisp", "curious", "eager", "gentle", "glowing",
        "happy", "hidden", "jolly", "kind", "lucky", "mighty", "neon", "nimble", "playful",
        "proud", "quick", "quiet", "shiny", "silent", "stellar", "sunny", "swift", "tidy", "witty",
    ];
    const NOUNS: [&str; 30] = [
        "cabin", "cactus", "canyon", "circuit", "comet", "eagle", "engine", "falcon", "forest",
        "garden", "harbor", "island", "knight", "lagoon", "meadow", "mountain", "nebula", "orchid",
        "otter", "panda", "pixel", "planet", "river", "rocket", "sailor", "squid", "star", "tiger",
        "wizard", "wolf",
    ];
    let bytes = Uuid::new_v4().into_bytes();
    format!(
        "{}-{}",
        ADJECTIVES[bytes[0] as usize % ADJECTIVES.len()],
        NOUNS[bytes[1] as usize % NOUNS.len()]
    )
}

/// Upstream `worktreeRun` failure message: trimmed stderr, else
/// trimmed stdout, else "Git failed".
fn git_failure(stdout: &str, stderr: &str) -> String {
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let stdout = stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    "Git failed".to_string()
}

/// `POST /api/worktree` (upstream `worktree.create`).
pub(crate) async fn worktree_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let project_id = match required_string(&request, "projectID") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(record) = project_record(&state, &project_id) else {
        return project_not_found(&project_id);
    };
    let canonical_project = PathBuf::from(&record.path);
    // Upstream loads the canonical project's strategy settings
    // before resolving the source: a missing canonical checkout
    // fails even when `from` is valid.
    if canonical_dir(&canonical_project).is_none() {
        return worktree_error(
            format!("Worktree directory unavailable: {}", record.path),
            None,
        );
    }
    // Source must be the project checkout or a saved inventory row.
    let from = match optional_string(&request, "from") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let source_raw = from
        .map(PathBuf::from)
        .unwrap_or_else(|| canonical_project.clone());
    let Some(source) = canonical_dir(&source_raw) else {
        return worktree_error(
            format!("Worktree directory unavailable: {}", source_raw.display()),
            None,
        );
    };
    let is_canonical = canonical_dir(&canonical_project).is_some_and(|c| c == source);
    let in_inventory = match inventory_rows(&state, &project_id) {
        Ok(rows) => rows.iter().any(|row| row.directory == slash(&source)),
        Err(error) => return internal_error(error),
    };
    if !is_canonical && !in_inventory {
        return worktree_error(
            format!(
                "Cannot create a worktree from {}: it is not a checkout of this project that supports worktrees, such as a git repository",
                slash(&source)
            ),
            None,
        );
    }
    let Some(repository) = git_discover(&source) else {
        return worktree_error(
            format!("Worktree directory unavailable: {}", slash(&source)),
            None,
        );
    };
    // Seed the canonical row only once a repository backs it
    // (upstream seeds at resolve, only for VCS projects).
    if is_canonical
        && let Err(error) = inventory_upsert(&state, &project_id, &slash(&source), None, false)
    {
        return internal_error(error);
    }
    let directory_field = match optional_string(&request, "directory") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let parent = directory_field.map(PathBuf::from).unwrap_or_else(|| {
        state
            .harness_root
            .join(".deep_agents")
            .join("worktree")
            .join(project_id.chars().take(6).collect::<String>())
    });
    if let Err(error) = std::fs::create_dir_all(&parent) {
        return worktree_error(error.to_string(), None);
    }
    // Upstream: `input.name ?? Slug.create()` — a present string is
    // used verbatim (even empty/whitespace-padded).
    let name = match optional_string(&request, "name") {
        Ok(Some(value)) => value,
        Ok(None) => slug_name(),
        Err(response) => return *response,
    };
    let mut suffix = 1usize;
    let mut destination = parent.join(&name);
    while destination.exists() {
        suffix += 1;
        if suffix > 10 {
            return worktree_error(
                format!(
                    "Worktree destination already exists: {}",
                    slash(&destination)
                ),
                None,
            );
        }
        destination = parent.join(format!("{name}-{suffix}"));
    }
    // Upstream schema: branch is Trim + NonEmpty (400 otherwise);
    // absent branch defaults to HEAD in the git strategy.
    let branch_owned;
    let branch: &str = match optional_string(&request, "branch") {
        Ok(None) => "HEAD",
        Ok(Some(value)) => {
            let trimmed = value.trim();
            if let Err(error) = stark_store::validate_branch_name(trimmed) {
                return invalid_request(&error, "branch");
            }
            branch_owned = trimmed.to_string();
            &branch_owned
        }
        Err(response) => return *response,
    };
    let (code, stdout, stderr) = run_git_plain(
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            &destination.to_string_lossy(),
            branch,
        ],
        &repository,
    );
    if code != 0 {
        // Git.WorktreeError always carries a computed forceRequired
        // (false for create) which upstream's handler encodes.
        return worktree_error(git_failure(&stdout, &stderr), Some(false));
    }
    let Some(destination) = canonical_dir(&destination) else {
        return worktree_error(
            format!("Worktree directory unavailable: {}", slash(&destination)),
            None,
        );
    };
    // Upstream re-discovers the created directory as a repository and
    // fails with "Created worktree could not be opened" otherwise.
    if git_discover(&destination).is_none() {
        return worktree_error("Created worktree could not be opened".to_string(), None);
    }
    let destination_text = slash(&destination);
    match inventory_upsert(&state, &project_id, &destination_text, Some("git"), true) {
        Ok(true) => publish_worktree_updated(&state, &project_id),
        Ok(false) => {}
        Err(error) => return internal_error(error),
    }
    if let Some(command_start) = record
        .commands_start
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        let command_start = command_start.to_string();
        let env_base = slash(&source);
        let env_path = destination_text.clone();
        let setup_message = command_start.clone();
        let setup = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut command = if cfg!(windows) {
                let mut c = std::process::Command::new("cmd");
                c.args(["/C", &command_start]);
                c
            } else {
                let mut c = std::process::Command::new("bash");
                c.args(["-lc", &command_start]);
                c
            };
            let output = command
                .current_dir(&destination)
                .env("OPENCODE_WORKTREE_BASE", &env_base)
                .env("OPENCODE_WORKTREE_PATH", &env_path)
                .stdin(Stdio::null())
                .output();
            match output {
                Ok(output) if output.status.success() => Ok(()),
                Ok(output) => {
                    let status = output
                        .status
                        .code()
                        .map(|code| format!(" (exit {code})"))
                        .unwrap_or_default();
                    let detail = String::from_utf8_lossy(&output.stderr);
                    let detail = detail.trim();
                    let mut message = format!("Command failed{status}: {}", setup_message);
                    if !detail.is_empty() {
                        message.push_str(&format!(": {detail}"));
                    }
                    Err(message)
                }
                Err(error) => Err(format!("Command failed: {setup_message}: {error}")),
            }
        })
        .await;
        let setup_failed = match setup {
            Ok(Ok(())) => None,
            Ok(Err(message)) => Some(message),
            Err(join_error) => Some(format!("Command failed: {join_error}")),
        };
        if let Some(message) = setup_failed {
            let _ = run_git_plain(
                &["worktree", "remove", "--force", &destination_text],
                &repository,
            );
            if matches!(
                inventory_remove(&state, &project_id, &destination_text),
                Ok(true)
            ) {
                publish_worktree_updated(&state, &project_id);
            }
            return worktree_error(message, None);
        }
    }
    Json(json!({"directory": destination_text})).into_response()
}

/// `DELETE /api/worktree` (upstream `worktree.remove`).
pub(crate) async fn worktree_remove_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let project_id = match required_string(&request, "projectID") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(record) = project_record(&state, &project_id) else {
        return project_not_found(&project_id);
    };
    let force = match request.get("force") {
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return invalid_request("force must be a boolean", "force");
        }
        None => return invalid_request("force is required", "force"),
    };
    let raw_directory = match required_string(&request, "directory") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(directory) = canonical_dir(std::path::Path::new(&raw_directory)) else {
        return worktree_error(
            format!("Worktree directory unavailable: {raw_directory}"),
            None,
        );
    };
    let directory_text = slash(&directory);
    let stored = match inventory_rows(&state, &project_id) {
        Ok(rows) => rows.into_iter().find(|row| row.directory == directory_text),
        Err(error) => return internal_error(error),
    };
    let Some(stored) = stored.filter(|row| row.strategy.is_some()) else {
        return worktree_error(
            format!("Invalid worktree directory: {directory_text}"),
            None,
        );
    };
    // Only the git strategy exists in Stark; refuse to destructively
    // remove rows recorded under an unknown strategy (upstream raises
    // StrategyUnavailableError and preserves dir + row).
    if stored.strategy.as_deref() != Some("git") {
        return worktree_error(
            format!(
                "Worktree strategy unavailable: {}",
                stored.strategy.as_deref().unwrap_or_default()
            ),
            None,
        );
    }
    let discard = |state: &ServerState| -> Response {
        if !force {
            return worktree_error(
                format!(
                    "Cannot check {directory_text} for changes because its repository is missing"
                ),
                Some(true),
            );
        }
        if let Err(error) = std::fs::remove_dir_all(&directory) {
            return worktree_error(error.to_string(), None);
        }
        match inventory_remove(state, &project_id, &directory_text) {
            Ok(true) => publish_worktree_updated(state, &project_id),
            Ok(false) => {}
            Err(error) => return internal_error(error),
        }
        StatusCode::NO_CONTENT.into_response()
    };
    if canonical_dir(std::path::Path::new(&record.path)).is_none() {
        return discard(&state);
    }
    let Some(repository) = git_main_root(&directory).or_else(|| git_discover(&directory)) else {
        return discard(&state);
    };
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&directory_text);
    let (code, stdout, stderr) = run_git_plain(&args, &repository);
    if code != 0 {
        let message = git_failure(&stdout, &stderr);
        // Upstream: /contains modified or untracked files|is dirty/i
        let lowered = message.to_ascii_lowercase();
        let force_required = lowered.contains("contains modified or untracked files")
            || lowered.contains("is dirty");
        // Git.WorktreeError always carries the computed boolean.
        return worktree_error(message, Some(force_required));
    }
    match inventory_remove(&state, &project_id, &directory_text) {
        Ok(true) => publish_worktree_updated(&state, &project_id),
        Ok(false) => {}
        Err(error) => return internal_error(error),
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/worktree/refresh` (upstream `worktree.refresh`):
/// prune missing rows and discover git worktrees from roots.
pub(crate) async fn worktree_refresh_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let project_id = match required_string(&request, "projectID") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(record) = project_record(&state, &project_id) else {
        return project_not_found(&project_id);
    };
    let canonical_project = PathBuf::from(&record.path);
    let mut changed = false;
    // Prune rows whose directories are gone.
    let stored_rows = match inventory_rows(&state, &project_id) {
        Ok(rows) => rows,
        Err(error) => return internal_error(error),
    };
    for row in &stored_rows {
        if !std::path::Path::new(&row.directory).is_dir() {
            match inventory_remove(&state, &project_id, &row.directory) {
                Ok(true) => changed = true,
                Ok(false) => {}
                Err(error) => return internal_error(error),
            }
        }
    }
    // Without the canonical checkout there are no strategies to
    // discover with: upstream refresh prunes only in that case.
    let mut roots: Vec<PathBuf> = Vec::new();
    if canonical_project.is_dir() {
        roots.push(canonical_project.clone());
        // Discovery roots: canonical checkout + unowned existing rows.
        for row in &stored_rows {
            if row.strategy.is_none() {
                let path = PathBuf::from(&row.directory);
                if path.is_dir() {
                    roots.push(path);
                }
            }
        }
    }
    let mut discovered: Vec<(String, Option<String>)> = Vec::new();
    for root in &roots {
        let Some(_repo) = git_discover(root) else {
            continue;
        };
        let (code, out, _) = run_git_plain(&["worktree", "list", "--porcelain"], root);
        if code != 0 {
            continue;
        }
        let mut index = 0usize;
        for line in out.lines() {
            let Some(entry) = line.strip_prefix("worktree ") else {
                continue;
            };
            let entry_path = PathBuf::from(entry.trim());
            if let Some(canonical) = canonical_dir(&entry_path) {
                let text = slash(&canonical);
                if !discovered.iter().any(|(d, _)| d == &text) {
                    discovered.push((
                        text,
                        if index == 0 {
                            None
                        } else {
                            Some("git".to_string())
                        },
                    ));
                }
            }
            index += 1;
        }
    }
    for (directory, strategy) in discovered {
        match inventory_upsert(&state, &project_id, &directory, strategy.as_deref(), false) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(error) => return internal_error(error),
        }
    }
    if changed {
        publish_worktree_updated(&state, &project_id);
    }
    StatusCode::NO_CONTENT.into_response()
}
