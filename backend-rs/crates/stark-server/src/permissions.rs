//! Permission routes — ports of upstream
//! `packages/server/src/handlers/permission.ts` over the canonical
//! `PermissionService` (stark-core). (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/permission.ts):
//! managed-policy statements and the plugin `permission.evaluate`
//! hook are not consulted; agent rules come from Stark's
//! scope-keyed permissions.json. See permission_service.rs.

use super::*;

use stark_core::PermissionService;
use stark_tools::PermissionAskInput;

/// Builds the permission service with its event relay channel.
/// Agent rules resolve from Stark's scope-keyed
/// `.deep_agents/permissions.json` (stark-policy).
pub(crate) fn build_permission_service(
    store: stark_store::ChatStore,
    harness_root: &std::path::Path,
) -> (
    Arc<PermissionService>,
    tokio::sync::broadcast::Receiver<ServerEvent>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(4096);
    let harness_root = harness_root.to_path_buf();
    let service = PermissionService::new(
        store,
        Arc::new(move |scope: &str| {
            stark_policy::PermissionSet::load_for(&harness_root, scope)
                .rules()
                .to_vec()
        }),
        Arc::new(move |event: ServerEvent| {
            let _ = tx.send(event);
        }),
    );
    (service, rx)
}

pub(crate) fn location_not_found(directory: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "LocationNotFoundError",
            "location": {"directory": directory},
            "message": format!("Location not found: {directory}"),
        })),
    )
        .into_response()
}

/// Builds the form service with its event relay channel (same
/// broadcast relay pattern as permissions).
pub(crate) fn build_form_service() -> (
    Arc<stark_core::FormService>,
    tokio::sync::broadcast::Receiver<ServerEvent>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(4096);
    let service = stark_core::FormService::new(Arc::new(move |event: ServerEvent| {
        let _ = tx.send(event);
    }));
    (service, rx)
}

/// `GET /api/form` (upstream `form.list`): location envelope +
/// pending forms.
pub(crate) async fn form_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = aliases::query_directory(&state, &query);
    if !std::path::Path::new(&directory).is_dir() {
        return location_not_found(&directory);
    }
    let project = location_project(&state, &directory);
    let forms: Vec<Value> = state
        .forms
        .list(None)
        .await
        .iter()
        .map(stark_core::FormInfo::to_json)
        .collect();
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": forms,
    }))
    .into_response()
}

fn invalid_request(message: String, field: &str) -> Response {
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

/// Resolves the plugin routes' location (upstream location
/// middleware runs before handlers): directory + project envelope
/// parts, or the tagged LocationNotFoundError response.
fn plugin_location(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
) -> Result<(String, Value), Box<Response>> {
    let directory = aliases::query_directory(state, query);
    if !std::path::Path::new(&directory).is_dir() {
        return Err(Box::new(location_not_found(&directory)));
    }
    let project = location_project(state, &directory);
    Ok((directory, project))
}

fn plugin_envelope(
    state: &ServerState,
    query: &std::collections::HashMap<String, String>,
    data: Value,
) -> Response {
    match plugin_location(state, query) {
        Ok((directory, project)) => Json(json!({
            "location": {"directory": directory, "project": project},
            "data": data,
        }))
        .into_response(),
        Err(response) => *response,
    }
}

/// Stark's plugin inventory in the upstream `Plugin.Info` shape:
/// compiled builtins only (no package/local/sdk plugins exist in
/// Stark yet — external JS hosts are Phase 11).
fn plugin_inventory() -> Vec<Value> {
    // Upstream internal generations are unconditional (the
    // home-memory flag gates its effect, not its listing).
    vec![
        json!({
            "id": stark_core::plugins::HOME_MEMORY_PLUGIN_ID,
            "source": {"type": "builtin"},
            "features": {"server": true},
            "state": {"status": "active"},
        }),
        json!({
            "id": stark_core::plugins::GOAL_PLUGIN_ID,
            "source": {"type": "builtin"},
            "features": {"server": true, "rpc": true},
            "state": {"status": "active"},
        }),
    ]
}

/// `GET /api/plugin` (upstream `plugin.list`).
pub(crate) async fn plugin_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    plugin_envelope(&state, &query, Value::Array(plugin_inventory()))
}

/// `GET /api/plugin/gui` (upstream `plugin.gui`): no Stark builtin
/// exports a `./gui-experimental` manifest, so every id 404s with
/// the upstream not-found shape.
pub(crate) async fn plugin_gui_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(id) = query.get("id") else {
        return bad_request("id is required".to_string()).into_response();
    };
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "PluginNotFoundError",
            "pluginID": id,
            "message": format!("No active plugin with a ./gui-experimental manifest: {id}"),
        })),
    )
        .into_response()
}

/// `POST /api/plugin/check` (upstream `plugin.check`): with no
/// package plugins in the inventory, a named target is not in the
/// current inventory; unnamed checks return the inventory as-is.
pub(crate) async fn plugin_check_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    // Payload decode first (non-string target), then location
    // resolution, then the inventory check (upstream order).
    let target = match request.get("target") {
        None => None,
        Some(value) => match value.as_str() {
            Some(target) => Some(target.to_string()),
            None => return bad_request("target must be a string".to_string()).into_response(),
        },
    };
    let (directory, project) = match plugin_location(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    if let Some(target) = target {
        return invalid_request(
            format!("Plugin package is not in the current server inventory: {target}"),
            "target",
        );
    }
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": Value::Array(plugin_inventory()),
    }))
    .into_response()
}

/// `POST /api/plugin/update` (upstream `plugin.update`): payload
/// decode, then location resolution, then the unknown-target
/// check; an empty target list is a no-op 204 once location
/// resolves. With no package plugins every named target is
/// unknown.
pub(crate) async fn plugin_update_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let Some(items) = request.get("targets").and_then(Value::as_array) else {
        return bad_request("targets must be an array".to_string()).into_response();
    };
    let mut targets: Vec<String> = Vec::new();
    for item in items {
        let Some(target) = item.as_str() else {
            return bad_request("targets must be an array of strings".to_string()).into_response();
        };
        targets.push(target.to_string());
    }
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    if !targets.is_empty() {
        return invalid_request(
            format!(
                "Plugin packages are not in the current server inventory: {}",
                targets.join(", ")
            ),
            "targets",
        );
    }
    StatusCode::NO_CONTENT.into_response()
}

fn permission_not_found(request_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "PermissionNotFoundError",
            "requestID": request_id,
            "message": format!("Permission request not found: {request_id}"),
        })),
    )
        .into_response()
}

fn session_not_found(session_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "SessionNotFoundError",
            "sessionID": session_id,
            "message": format!("Session not found: {session_id}"),
        })),
    )
        .into_response()
}

fn conflict(resource: &str, message: String) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "_tag": "ConflictError",
            "message": message,
            "resource": resource,
        })),
    )
        .into_response()
}

fn saved_info(row: &stark_store::SavedPermission) -> Value {
    json!({
        "id": row.id,
        "projectID": row.project_id,
        "action": row.action,
        "resource": row.resource,
        "time": {"created": row.created_ms, "updated": row.updated_ms},
    })
}

pub(crate) fn location_project(state: &ServerState, directory: &str) -> Value {
    match state.registry.find_by_path(directory) {
        Some(record) => json!({
            "id": record.id,
            "directory": record.path,
            "canonical": record.path,
        }),
        None => {
            let id = stark_store::canonical_workspace_id(directory);
            json!({"id": id, "directory": directory, "canonical": directory})
        }
    }
}

/// `GET /api/permission/request` (upstream
/// `permission.request.list`): location envelope + pending list.
pub(crate) async fn permission_request_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = aliases::query_directory(&state, &query);
    if !std::path::Path::new(&directory).is_dir() {
        return location_not_found(&directory);
    }
    let project = location_project(&state, &directory);
    let requests: Vec<Value> = state
        .permissions
        .list()
        .await
        .iter()
        .map(stark_core::PermissionRequest::to_json)
        .collect();
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": requests,
    }))
    .into_response()
}

/// `GET /api/permission/saved` (upstream `permission.saved.list`).
pub(crate) async fn permission_saved_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Some(directory) = query.get("directory")
        && !std::path::Path::new(directory).is_dir()
    {
        return location_not_found(directory);
    }
    let project_id = query.get("projectID").cloned().unwrap_or_else(|| {
        let directory = aliases::query_directory(&state, &query);
        match state.registry.find_by_path(&directory) {
            Some(record) => record.id,
            None => stark_store::canonical_workspace_id(&directory),
        }
    });
    match state.store.permission_saved_list(Some(&project_id)).await {
        Ok(rows) => Json(json!({
            "data": rows.iter().map(saved_info).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// `PATCH /api/permission/saved/:id` (upstream
/// `permission.saved.update`).
pub(crate) async fn permission_saved_update_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let action = match request.get("action") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return crate::projects::invalid_request("action must be a string", "action"),
    };
    let resource = match request.get("resource") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return crate::projects::invalid_request("resource must be a string", "resource");
        }
    };
    match state
        .store
        .permission_saved_update(&id, action.as_deref(), resource.as_deref())
        .await
    {
        Ok(row) => Json(json!({"data": saved_info(&row)})).into_response(),
        Err(stark_store::StoreError::SavedPermissionNotFound(_)) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "PermissionSavedNotFoundError",
                "id": id,
                "message": format!("Saved permission not found: {id}"),
            })),
        )
            .into_response(),
        Err(stark_store::StoreError::SavedPermissionConflict { action, resource }) => conflict(
            &id,
            format!("A saved permission already allows {action} for {resource}"),
        ),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// `DELETE /api/permission/saved/:id` (upstream
/// `permission.saved.remove`): always 204.
pub(crate) async fn permission_saved_remove_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let _ = state.store.permission_saved_remove(&id).await;
    StatusCode::NO_CONTENT.into_response()
}

fn string_array(
    request: &Value,
    field: &str,
    required: bool,
) -> Result<Option<Vec<String>>, Box<Response>> {
    match request.get(field) {
        None => {
            if required {
                Err(Box::new(crate::projects::invalid_request(
                    &format!("{field} is required"),
                    field,
                )))
            } else {
                Ok(None)
            }
        }
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(Box::new(crate::projects::invalid_request(
                    &format!("{field} must contain at most 64 items"),
                    field,
                )));
            }
            let mut values = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(text) if text.len() <= 4096 => values.push(text.to_string()),
                    Some(_) => {
                        return Err(Box::new(crate::projects::invalid_request(
                            &format!("{field} items must be at most 4096 characters"),
                            field,
                        )));
                    }
                    None => {
                        return Err(Box::new(crate::projects::invalid_request(
                            &format!("{field} must contain only strings"),
                            field,
                        )));
                    }
                }
            }
            Ok(Some(values))
        }
        Some(_) => Err(Box::new(crate::projects::invalid_request(
            &format!("{field} must be an array"),
            field,
        ))),
    }
}

/// `POST /api/session/:sessionID/permission` (upstream
/// `session.permission.create`): evaluate and maybe ask.
pub(crate) async fn session_permission_create_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let Some(action) = request.get("action").and_then(Value::as_str) else {
        return crate::projects::invalid_request("action is required", "action");
    };
    let resources = match string_array(&request, "resources", true) {
        Ok(Some(values)) => values,
        Ok(None) => Vec::new(),
        Err(response) => return *response,
    };
    let save = match string_array(&request, "save", false) {
        Ok(values) => values,
        Err(response) => return *response,
    };
    let metadata = match request.get("metadata") {
        None => None,
        Some(value @ Value::Object(_)) => {
            if serde_json::to_string(value)
                .map(|text| text.len())
                .unwrap_or(usize::MAX)
                > 16384
            {
                return crate::projects::invalid_request(
                    "metadata must be at most 16384 bytes",
                    "metadata",
                );
            }
            // `required` is service-set only (upstream managed-ask
            // path); never honor a client-supplied flag.
            let mut value = value.clone();
            if let Some(object) = value.as_object_mut() {
                let _ = object.remove("required");
            }
            Some(value)
        }
        Some(_) => {
            return crate::projects::invalid_request("metadata must be an object", "metadata");
        }
    };
    let source = match request.get("source") {
        None => None,
        Some(value @ Value::Object(_)) => {
            let valid = value.get("type").and_then(Value::as_str) == Some("tool")
                && value.get("messageID").and_then(Value::as_str).is_some()
                && value.get("id").and_then(Value::as_str).is_some();
            if !valid {
                return crate::projects::invalid_request(
                    "source must be a tool source with messageID and id",
                    "source",
                );
            }
            Some(value.clone())
        }
        Some(_) => return crate::projects::invalid_request("source must be an object", "source"),
    };
    let agent = match request.get("agent") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return crate::projects::invalid_request("agent must be a string", "agent"),
    };
    let id = match request.get("id") {
        None => None,
        Some(Value::String(text)) if text.starts_with("per") => Some(text.clone()),
        Some(Value::String(_)) => {
            return crate::projects::invalid_request("id must start with per", "id");
        }
        Some(_) => return crate::projects::invalid_request("id must be a string", "id"),
    };
    let input = PermissionAskInput {
        id,
        session_id: session_id.clone(),
        agent,
        action: action.to_string(),
        resources,
        save,
        metadata,
        source,
        unattended: None,
    };
    let result = state.permissions.ask(input).await;
    match result {
        Ok(asked) => Json(json!({
            "data": {"id": asked.id, "effect": asked.effect}
        }))
        .into_response(),
        Err(stark_tools::PermissionAskError::SessionNotFound) => session_not_found(&session_id),
        Err(stark_tools::PermissionAskError::AlreadyExists(id)) => {
            conflict(&id, format!("Permission request already pending: {id}"))
        }
        Err(stark_tools::PermissionAskError::Internal(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(error) => bad_request(format!("{error:?}")).into_response(),
    }
}

/// `GET /api/session/:sessionID/permission` (upstream
/// `session.permission.list`).
pub(crate) async fn session_permission_list_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    let requests: Vec<Value> = state
        .permissions
        .for_session(&session_id)
        .await
        .iter()
        .map(stark_core::PermissionRequest::to_json)
        .collect();
    Json(json!({"data": requests})).into_response()
}

async fn owned_request(
    state: &ServerState,
    session_id: &str,
    request_id: &str,
) -> Result<stark_core::PermissionRequest, Box<Response>> {
    match state.permissions.get(request_id).await {
        Some(request) if request.session_id == session_id => Ok(request),
        _ => Err(Box::new(permission_not_found(request_id))),
    }
}

/// `GET /api/session/:sessionID/permission/:requestID`.
pub(crate) async fn session_permission_get_handler(
    State(state): State<ServerState>,
    Path((session_id, request_id)): Path<(String, String)>,
) -> Response {
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    match owned_request(&state, &session_id, &request_id).await {
        Ok(request) => Json(json!({"data": request.to_json()})).into_response(),
        Err(response) => *response,
    }
}

/// `POST /api/session/:sessionID/permission/:requestID/reply`.
pub(crate) async fn session_permission_reply_handler(
    State(state): State<ServerState>,
    Path((session_id, request_id)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    // Payload decode precedes handler checks (upstream order).
    let Some(decision) = request.get("decision").and_then(Value::as_str) else {
        return crate::projects::invalid_request("decision is required", "decision");
    };
    if !matches!(decision, "once" | "always" | "reject") {
        return crate::projects::invalid_request(
            "decision must be once, always, or reject",
            "decision",
        );
    }
    let message = match request.get("message") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return crate::projects::invalid_request("message must be a string", "message");
        }
    };
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return session_not_found(&session_id);
    }
    if owned_request(&state, &session_id, &request_id)
        .await
        .is_err()
    {
        return permission_not_found(&request_id);
    }
    match state
        .permissions
        .reply(&request_id, decision, message.as_deref())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(stark_tools::PermissionAskError::NotFound) => permission_not_found(&request_id),
        Err(stark_tools::PermissionAskError::Internal(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(error) => bad_request(format!("{error:?}")).into_response(),
    }
}
