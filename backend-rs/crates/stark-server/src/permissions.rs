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
use stark_js_host::{
    ContextBridge, ContextBridgeFuture, FormBridge, FormBridgeError, FormBridgeFuture,
};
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

/// Bridges the server's shared `FormService` to JS plugins
/// (`ctx.session.form` / host `formCall` + `formAskStart`). Error tags
/// follow upstream `Form.*Error` names; `Interrupted` maps to
/// `Form.InterruptedError`.
pub(crate) struct ServerFormBridge {
    forms: Arc<stark_core::FormService>,
    /// Present in production: validates the session exists like
    /// upstream `sessionForms` (`sessions.get(sessionID)`); unit
    /// tests for the pure form mapping omit it.
    store: Option<stark_store::ChatStore>,
}

impl ServerFormBridge {
    #[cfg(test)]
    pub(crate) fn new(forms: Arc<stark_core::FormService>) -> Self {
        Self { forms, store: None }
    }

    pub(crate) fn with_store(
        forms: Arc<stark_core::FormService>,
        store: stark_store::ChatStore,
    ) -> Self {
        Self {
            forms,
            store: Some(store),
        }
    }

    /// Upstream `sessionForms` resolves the session before the
    /// operation; checked here for list/create/ask (an unknown
    /// session is `Session.NotFoundError`). get/state/reply/cancel
    /// carry no session id over the bridge and enforce ownership in
    /// the JS host instead.
    async fn require_session(&self, session_id: &str) -> Result<(), FormBridgeError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        if !session_id.is_empty() && matches!(store.get_chat(session_id).await, Ok(Some(_))) {
            return Ok(());
        }
        Err(FormBridgeError::new(
            "Session.NotFoundError",
            format!("Session not found: {session_id}"),
        )
        .with_id(session_id))
    }
}

pub(crate) fn server_form_bridge(
    forms: Arc<stark_core::FormService>,
    store: stark_store::ChatStore,
) -> Arc<dyn FormBridge> {
    Arc::new(ServerFormBridge::with_store(forms, store))
}

/// Bridges the server's shared services/state to JS plugins for
/// server-backed `ctx` domains (`permission`, `credential`, `agent`,
/// `model`, `provider`, `mcp`, `reference`).
pub(crate) struct ServerContextBridge {
    state: ServerState,
}

pub(crate) fn server_context_bridge(state: ServerState) -> Arc<dyn ContextBridge> {
    Arc::new(ServerContextBridge { state })
}

/// Builds a tagged bridge error in the tagged envelope shape the JS
/// host rethrows (`_tag`, `message`, optional field).
fn context_bridge_invalid(message: impl Into<String>, field: &str) -> FormBridgeError {
    FormBridgeError::new("InvalidRequestError", message).with_field(field)
}

fn context_bridge_required_str(input: &Value, field: &str) -> Result<String, FormBridgeError> {
    match input.get(field) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(context_bridge_invalid(
            format!("{field} must be a non-empty string"),
            field,
        )),
        _ => Err(context_bridge_invalid(
            format!("{field} is required"),
            field,
        )),
    }
}

fn context_bridge_string_array(
    input: &Value,
    field: &str,
    required: bool,
) -> Result<Option<Vec<String>>, FormBridgeError> {
    match input.get(field) {
        None | Some(Value::Null) if !required => Ok(None),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(text) => values.push(text.to_string()),
                    None => {
                        return Err(context_bridge_invalid(
                            format!("{field} must contain only strings"),
                            field,
                        ));
                    }
                }
            }
            Ok(Some(values))
        }
        None | Some(Value::Null) => Err(context_bridge_invalid(
            format!("{field} is required"),
            field,
        )),
        Some(_) => Err(context_bridge_invalid(
            format!("{field} must be an array of strings"),
            field,
        )),
    }
}

fn permission_bridge_error(
    error: stark_tools::PermissionAskError,
    session_id: &str,
    request_id: Option<&str>,
) -> FormBridgeError {
    use stark_tools::PermissionAskError as E;
    match error {
        E::Blocked {
            message,
            permission,
            ..
        } => {
            let message = if message.is_empty() {
                format!("Permission denied: {permission}")
            } else {
                message
            };
            FormBridgeError::new("Permission.BlockedError", message)
        }
        E::Declined => FormBridgeError::new("Permission.DeclinedError", "Permission declined"),
        E::Cancelled => FormBridgeError::new(
            "Permission.CancelledError",
            "Permission request cancelled because the location shut down.",
        ),
        E::Corrected(feedback) => FormBridgeError::new("Permission.CorrectedError", feedback),
        E::NotFound => FormBridgeError::new(
            "Permission.NotFoundError",
            format!(
                "Permission request not found: {}",
                request_id.unwrap_or_default()
            ),
        ),
        E::SessionNotFound => FormBridgeError::new(
            "SessionNotFoundError",
            format!("Session not found: {session_id}"),
        ),
        E::AlreadyExists(id) => FormBridgeError::new(
            "Permission.AlreadyExistsError",
            format!("Permission request already pending: {id}"),
        )
        .with_id(id),
        E::Internal(message) => FormBridgeError::new("InternalError", message),
    }
}

fn context_bridge_permission(
    state: &ServerState,
    method: &str,
    input: Value,
    cancel: CancellationToken,
) -> ContextBridgeFuture<'static, Value> {
    let state = state.clone();
    let method = method.to_string();
    Box::pin(async move {
        match method.as_str() {
            "list" => {
                let session_id = context_bridge_required_str(&input, "sessionID")?;
                if state
                    .store
                    .get_chat(&session_id)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    return Err(FormBridgeError::new(
                        "SessionNotFoundError",
                        format!("Session not found: {session_id}"),
                    ));
                }
                let requests: Vec<Value> = state
                    .permissions
                    .for_session(&session_id)
                    .await
                    .iter()
                    .map(stark_core::PermissionRequest::to_json)
                    .collect();
                Ok(Value::Array(requests))
            }
            "get" => {
                let session_id = context_bridge_required_str(&input, "sessionID")?;
                let request_id = context_bridge_required_str(&input, "requestID")?;
                if state
                    .store
                    .get_chat(&session_id)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    return Err(FormBridgeError::new(
                        "SessionNotFoundError",
                        format!("Session not found: {session_id}"),
                    ));
                }
                match state.permissions.get(&request_id).await {
                    Some(request) if request.session_id == session_id => Ok(request.to_json()),
                    _ => Err(FormBridgeError::new(
                        "Permission.NotFoundError",
                        format!("Permission request not found: {request_id}"),
                    )),
                }
            }
            "reply" => {
                let decision = context_bridge_required_str(&input, "decision")?;
                if !matches!(decision.as_str(), "once" | "always" | "reject") {
                    return Err(context_bridge_invalid(
                        "decision must be once, always, or reject",
                        "decision",
                    ));
                }
                let message = match input.get("message") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(_) => {
                        return Err(context_bridge_invalid(
                            "message must be a string",
                            "message",
                        ));
                    }
                };
                let session_id = context_bridge_required_str(&input, "sessionID")?;
                let request_id = context_bridge_required_str(&input, "requestID")?;
                if state
                    .store
                    .get_chat(&session_id)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    return Err(FormBridgeError::new(
                        "SessionNotFoundError",
                        format!("Session not found: {session_id}"),
                    ));
                }
                match state.permissions.get(&request_id).await {
                    Some(request) if request.session_id == session_id => {}
                    _ => {
                        return Err(FormBridgeError::new(
                            "Permission.NotFoundError",
                            format!("Permission request not found: {request_id}"),
                        ));
                    }
                }
                match state
                    .permissions
                    .reply(&request_id, &decision, message.as_deref())
                    .await
                {
                    Ok(()) => Ok(Value::Null),
                    Err(error) => Err(permission_bridge_error(
                        error,
                        &session_id,
                        Some(&request_id),
                    )),
                }
            }
            "assert" => {
                let session_id = context_bridge_required_str(&input, "sessionID")?;
                let action = context_bridge_required_str(&input, "action")?;
                let resources =
                    context_bridge_string_array(&input, "resources", true)?.unwrap_or_default();
                let save = context_bridge_string_array(&input, "save", false)?;
                let agent = match input.get("agent") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(_) => {
                        return Err(context_bridge_invalid("agent must be a string", "agent"));
                    }
                };
                let metadata = match input.get("metadata") {
                    None | Some(Value::Null) => None,
                    Some(value @ Value::Object(_)) => Some(value.clone()),
                    Some(_) => {
                        return Err(context_bridge_invalid(
                            "metadata must be an object",
                            "metadata",
                        ));
                    }
                };
                let source = match input.get("source") {
                    None | Some(Value::Null) => None,
                    Some(value @ Value::Object(_)) => Some(value.clone()),
                    Some(_) => {
                        return Err(context_bridge_invalid("source must be an object", "source"));
                    }
                };
                let ask = stark_tools::PermissionAskInput {
                    id: None,
                    session_id: session_id.clone(),
                    agent,
                    action,
                    resources,
                    save,
                    metadata,
                    source,
                    unattended: None,
                };
                match state.permissions.assert(ask, cancel).await {
                    Ok(()) => Ok(Value::Null),
                    Err(error) => Err(permission_bridge_error(error, &session_id, None)),
                }
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown permission method: {other}"),
            )),
        }
    })
}

fn context_bridge_credential(
    state: &ServerState,
    method: &str,
    input: Value,
) -> ContextBridgeFuture<'static, Value> {
    let store = state.store.clone();
    let method = method.to_string();
    Box::pin(async move {
        match method.as_str() {
            "activate" => {
                let credential_id = context_bridge_required_str(&input, "credentialID")?;
                match store.credential_activate(&credential_id).await {
                    Ok(true) => Ok(Value::Null),
                    Ok(false) => Err(FormBridgeError::new(
                        "CredentialNotFoundError",
                        format!("credential not found: {credential_id}"),
                    )),
                    Err(error) => Err(FormBridgeError::new(
                        "InvalidRequestError",
                        error.to_string(),
                    )),
                }
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown credential method: {other}"),
            )),
        }
    })
}

fn context_bridge_agent(
    state: &ServerState,
    method: &str,
    input: Value,
) -> ContextBridgeFuture<'static, Value> {
    let state = state.clone();
    let method = method.to_string();
    Box::pin(async move {
        let registry = crate::agent_registry(&state);
        match method.as_str() {
            "list" => Ok(Value::Array(
                registry
                    .list()
                    .iter()
                    .map(crate::aliases::agent_info)
                    .collect(),
            )),
            "get" => {
                let agent_id = context_bridge_required_str(&input, "agentID")?;
                match registry.get(&agent_id) {
                    Some(agent) => Ok(crate::aliases::agent_info(agent)),
                    None => Err(FormBridgeError::new(
                        "AgentNotFoundError",
                        format!("agent not found: {agent_id}"),
                    )),
                }
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown agent method: {other}"),
            )),
        }
    })
}

fn context_bridge_model(
    state: &ServerState,
    method: &str,
    input: Value,
) -> ContextBridgeFuture<'static, Value> {
    let config = state.config.clone();
    let method = method.to_string();
    Box::pin(async move {
        match method.as_str() {
            "list" => {
                if let Some(types) = input.get("types").and_then(Value::as_array) {
                    let wants_chat = types.iter().any(|kind| kind.as_str() == Some("chat"));
                    if !wants_chat {
                        return Ok(Value::Array(Vec::new()));
                    }
                }
                let mut models = Vec::new();
                for provider in config.provider_summaries() {
                    for model in &provider.models {
                        models.push(crate::aliases::model_info(&provider.id, model));
                    }
                }
                Ok(Value::Array(models))
            }
            "default" => {
                let summaries = config.provider_summaries();
                let active = config.active_provider();
                let found = summaries
                    .iter()
                    .find(|provider| provider.id == active)
                    .and_then(|provider| {
                        provider
                            .models
                            .iter()
                            .find(|model| {
                                model.id == provider.default_model
                                    || model.key == provider.default_model
                            })
                            .map(|model| crate::aliases::model_info(&provider.id, model))
                    })
                    .unwrap_or(Value::Null);
                Ok(found)
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown model method: {other}"),
            )),
        }
    })
}

fn provider_info(provider: &stark_config::ProviderSummary) -> Value {
    json!({
        "id": provider.id,
        "name": provider.label,
        "activation": "auto",
        "package": "",
    })
}

fn context_bridge_provider(
    state: &ServerState,
    method: &str,
    input: Value,
) -> ContextBridgeFuture<'static, Value> {
    let config = state.config.clone();
    let method = method.to_string();
    Box::pin(async move {
        match method.as_str() {
            "list" => Ok(Value::Array(
                config
                    .provider_summaries()
                    .iter()
                    .map(provider_info)
                    .collect(),
            )),
            "get" => {
                let provider_id = context_bridge_required_str(&input, "providerID")?;
                match config
                    .provider_summaries()
                    .into_iter()
                    .find(|provider| provider.id.eq_ignore_ascii_case(&provider_id))
                {
                    Some(provider) => Ok(provider_info(&provider)),
                    None => Err(FormBridgeError::new(
                        "ProviderNotFoundError",
                        format!("provider not found: {provider_id}"),
                    )),
                }
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown provider method: {other}"),
            )),
        }
    })
}

fn context_bridge_reference(
    state: &ServerState,
    method: &str,
) -> ContextBridgeFuture<'static, Value> {
    let state = state.clone();
    let method = method.to_string();
    Box::pin(async move {
        match method.as_str() {
            "list" => {
                let workspace = state.harness_root.clone();
                let documents: Vec<(String, Value)> =
                    stark_config::document::load_documents(&state.harness_root, Some(&workspace))
                        .into_iter()
                        .map(|entry| (entry.source, entry.value))
                        .collect();
                let references = stark_core::references::list_references(
                    &documents,
                    &workspace,
                    &state.harness_root,
                );
                let out: Vec<Value> = references
                    .iter()
                    .map(|reference| {
                        use stark_core::references::ReferenceSource;
                        let source = match &reference.source {
                            ReferenceSource::Local { path, .. } => {
                                json!({"type": "local", "path": path})
                            }
                            ReferenceSource::Git {
                                repository, branch, ..
                            } => {
                                let mut source = json!({"type": "git", "repository": repository});
                                if let Some(branch) = branch {
                                    source["branch"] = json!(branch);
                                }
                                source
                            }
                        };
                        let mut info = json!({
                            "name": reference.name,
                            "path": reference.path,
                            "source": source,
                        });
                        if let Some(description) = &reference.description {
                            info["description"] = json!(description);
                        }
                        if let Some(hidden) = reference.hidden {
                            info["hidden"] = json!(hidden);
                        }
                        info
                    })
                    .collect();
                Ok(Value::Array(out))
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown reference method: {other}"),
            )),
        }
    })
}

impl ContextBridge for ServerContextBridge {
    fn call<'a>(
        &'a self,
        domain: &'a str,
        method: &'a str,
        input: Value,
        cancel: CancellationToken,
    ) -> ContextBridgeFuture<'a, Value> {
        match domain {
            "permission" => context_bridge_permission(&self.state, method, input, cancel),
            "credential" => context_bridge_credential(&self.state, method, input),
            "agent" => context_bridge_agent(&self.state, method, input),
            "model" => context_bridge_model(&self.state, method, input),
            "provider" => context_bridge_provider(&self.state, method, input),
            "mcp" => {
                let method = method.to_string();
                Box::pin(async move {
                    match method.as_str() {
                        "list" => {
                            let servers: Vec<Value> = stark_tools::McpManager::global()
                                .map(|manager| {
                                    manager
                                        .status_snapshot()
                                        .iter()
                                        .map(mcp_server_info)
                                        .collect()
                                })
                                .unwrap_or_default();
                            Ok(Value::Array(servers))
                        }
                        other => Err(FormBridgeError::new(
                            "InvalidRequestError",
                            format!("unknown mcp method: {other}"),
                        )),
                    }
                })
            }
            "reference" => context_bridge_reference(&self.state, method),
            other => Box::pin(async move {
                Err(FormBridgeError::new(
                    "InvalidRequestError",
                    format!("unknown context bridge domain: {other}"),
                ))
            }),
        }
    }
}

fn form_bridge_invalid(message: impl Into<String>, field: Option<&str>) -> FormBridgeError {
    let mut error = FormBridgeError::new("Form.InvalidFormError", message);
    if let Some(field) = field {
        error = error.with_field(field);
    }
    error
}

fn form_create_input_from_json(
    input: &Value,
) -> Result<stark_core::FormCreateInput, FormBridgeError> {
    let object = input
        .as_object()
        .ok_or_else(|| form_bridge_invalid("form create input must be an object", None))?;
    let id = match object.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id.is_empty() => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return Err(form_bridge_invalid("id must be a string", Some("id"))),
    };
    let session_id = object
        .get("sessionID")
        .and_then(Value::as_str)
        .ok_or_else(|| form_bridge_invalid("sessionID must be a string", Some("sessionID")))?
        .to_string();
    let title = object
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| form_bridge_invalid("title must be a string", Some("title")))?
        .to_string();
    let metadata = match object.get("metadata") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return Err(form_bridge_invalid(
                "metadata must be an object",
                Some("metadata"),
            ));
        }
    };
    let fields = object
        .get("fields")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| form_bridge_invalid("fields must be an array", Some("fields")))?;
    Ok(stark_core::FormCreateInput {
        id,
        session_id,
        title,
        metadata,
        fields,
    })
}

fn form_bridge_error(error: stark_core::FormError) -> FormBridgeError {
    use stark_core::FormError as F;
    match error {
        F::NotFound(id) => {
            FormBridgeError::new("Form.NotFoundError", format!("Form not found: {id}")).with_id(id)
        }
        F::AlreadySettled(id) => FormBridgeError::new(
            "Form.AlreadySettledError",
            format!("Form already settled: {id}"),
        )
        .with_id(id),
        F::AlreadyExists(id) => FormBridgeError::new(
            "Form.AlreadyExistsError",
            format!("Form already exists: {id}"),
        )
        .with_id(id),
        F::InvalidAnswer { id, message } => {
            FormBridgeError::new("Form.InvalidAnswerError", message).with_id(id)
        }
        F::InvalidForm(message) => {
            FormBridgeError::new("Form.InvalidFormError", message).with_field("fields")
        }
        F::Interrupted => FormBridgeError::new("Form.InterruptedError", "Form ask interrupted"),
    }
}

impl FormBridge for ServerFormBridge {
    fn create<'a>(&'a self, input: Value) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            let input = form_create_input_from_json(&input)?;
            self.require_session(&input.session_id).await?;
            let info = self.forms.create(input).await.map_err(form_bridge_error)?;
            Ok(info.to_json())
        })
    }

    fn ask<'a>(&'a self, input: Value, cancel: CancellationToken) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            let input = form_create_input_from_json(&input)?;
            self.require_session(&input.session_id).await?;
            let state = stark_core::FormService::ask(&self.forms, input, cancel)
                .await
                .map_err(form_bridge_error)?;
            Ok(state.to_json())
        })
    }

    fn get<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            let info = self.forms.get(id).await.map_err(form_bridge_error)?;
            let state = self.forms.state(id).await.map_err(form_bridge_error)?;
            let mut detail = info.to_json();
            detail["state"] = state.to_json();
            Ok(detail)
        })
    }

    fn state<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            let state = self.forms.state(id).await.map_err(form_bridge_error)?;
            Ok(state.to_json())
        })
    }

    fn list<'a>(&'a self, session_id: Option<&'a str>) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            let requested = session_id.filter(|id| !id.is_empty());
            if requested.is_none() && self.store.is_some() {
                return Err(FormBridgeError::new(
                    "InvalidRequestError",
                    "sessionID must be a string",
                )
                .with_field("sessionID"));
            }
            if let Some(requested) = requested {
                self.require_session(requested).await?;
            }
            let forms: Vec<Value> = self
                .forms
                .list(requested)
                .await
                .iter()
                .map(stark_core::FormInfo::to_json)
                .collect();
            Ok(Value::Array(forms))
        })
    }

    fn reply<'a>(&'a self, id: &'a str, answer: Value) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            self.forms
                .reply(id, answer)
                .await
                .map_err(form_bridge_error)?;
            Ok(Value::Null)
        })
    }

    fn cancel<'a>(&'a self, id: &'a str, message: Option<&'a str>) -> FormBridgeFuture<'a, Value> {
        Box::pin(async move {
            self.forms
                .cancel(id, message)
                .await
                .map_err(form_bridge_error)?;
            Ok(Value::Null)
        })
    }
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

fn invalid_request(message: String, field: Option<&str>) -> Response {
    let mut body = json!({
        "_tag": "InvalidRequestError",
        "message": message,
    });
    if let Some(field) = field {
        body["field"] = json!(field);
    }
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn service_unavailable(message: String, service: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "_tag": "ServiceUnavailableError",
            "message": message,
            "service": service,
        })),
    )
        .into_response()
}

/// Resolves the plugin routes' location (upstream location
/// middleware runs before handlers): directory + project envelope
/// parts, or the tagged LocationNotFoundError response.
pub(crate) fn plugin_location(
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
/// compiled builtins (always listed active — the home-memory flag
/// gates its effect, not its listing) followed by discovered
/// external plugins. Local JS plugins activate through the
/// `stark-js-host` (Phase 11); load failures list as `failed`
/// with the host's error, and package plugins list as `failed`
/// (no npm installer in this host yet).
fn plugin_inventory_harness(harness: &std::path::Path) -> Vec<Value> {
    let mut plugins = vec![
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
    ];
    plugins.extend(discovered_plugins_harness(harness));
    plugins
}

fn duplicate_plugin_failed(source: Value, id: &str) -> Value {
    let mut failed = discovered_plugin_failed(source, &format!("Duplicate plugin ID: {id}"));
    failed["id"] = json!(id);
    failed
}

fn discovered_plugin_failed(source: Value, error: &str) -> Value {
    let digest = stark_store::blob_hash(format!("{source}:{error}").as_bytes());
    json!({
        "source": source,
        "features": {"server": true},
        "state": {
            "status": "failed",
            "error": error,
            "ref": format!("err_{}", &digest[..8]),
        },
    })
}

/// Lexical absolute-path normalization (`.`/`..` resolution without
/// touching the filesystem), for configured local plugin targets.
fn normalize_plugin_path(path: std::path::PathBuf) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether a plugin directory resolves a server/gui entrypoint
/// (upstream `Host.resolve` gate): conventional server/index files
/// at the root, a `gui-experimental` entry, or package.json exports
/// naming `.`/`./server`/`./gui-experimental`.
fn plugin_dir_has_entrypoint(dir: &std::path::Path) -> bool {
    for name in [
        "server.ts",
        "server.js",
        "server.mjs",
        "server.cjs",
        "index.ts",
        "index.js",
        "index.mjs",
        "index.cjs",
    ] {
        if dir.join(name).is_file() {
            return true;
        }
    }
    if dir.join("gui-experimental").exists() {
        return true;
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json"))
        && let Ok(value) = serde_json::from_str::<Value>(&text)
    {
        match value.get("exports") {
            Some(Value::String(_)) => return true,
            Some(Value::Object(exports)) => {
                return exports.contains_key(".")
                    || exports.contains_key("./server")
                    || exports.contains_key("./gui-experimental");
            }
            _ => {}
        }
    }
    false
}

/// `file://` URL to path (upstream `fileURLToPath` approximation:
/// percent-decoding plus Windows drive-letter handling).
fn file_url_to_path(target: &str) -> String {
    let rest = target.strip_prefix("file://").unwrap_or(target);
    let bytes = rest.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                decoded.push(byte);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&decoded).to_string();
    let bytes = decoded.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
        decoded[1..].to_string()
    } else {
        decoded
    }
}

/// Plugin discovery (upstream `PluginSourceDirectory.discover` +
/// config `plugins` operations): scans the harness
/// `.deep_agents/{plugin,plugins}` directories (`.ts`/`.js` files
/// and entrypoint-bearing directories, sorted by target), then
/// applies configured entries from global config documents in
/// order (legacy `plugin` before native `plugins`, like upstream
/// normalize) — `file://` and `./`/`../` targets resolve against
/// the document directory, absolute file targets are dropped
/// (upstream requires directories), bare specs are package
/// targets, selectors (`*`, `prefix.*`) are no-ops until the JS
/// host exists, and `-target` entries disable earlier ones in
/// place. Local plugins then activate through the JS host;
/// failures list with the host error. Package plugins list failed
/// (no npm installer yet).
fn discovered_plugins_harness(harness_root: &std::path::Path) -> Vec<Value> {
    // (key, source json, enabled, options) in operation order;
    // removes disable in place (upstream Map position retention).
    let mut ops: Vec<(String, Value, bool, Value)> = Vec::new();
    fn apply_add(
        ops: &mut Vec<(String, Value, bool, Value)>,
        key: String,
        source: Value,
        options: Value,
    ) {
        if let Some(existing) = ops.iter_mut().find(|(k, _, _, _)| *k == key) {
            existing.1 = source;
            existing.2 = true;
            existing.3 = options;
        } else {
            ops.push((key, source, true, options));
        }
    }
    fn apply_remove(ops: &mut [(String, Value, bool, Value)], key: &str) {
        for (k, _, enabled, _) in ops.iter_mut() {
            if k == key {
                *enabled = false;
            }
        }
    }

    let harness = harness_root.to_path_buf();
    for dir_name in ["plugin", "plugins"] {
        let dir = harness.join(".deep_agents").join(dir_name);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<std::path::PathBuf> =
            entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for target in children {
            let Ok(metadata) = std::fs::metadata(&target) else {
                continue;
            };
            let is_source_file = target
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "ts" || ext == "js");
            if metadata.is_file() && !is_source_file {
                continue;
            }
            if !metadata.is_file() && !metadata.is_dir() {
                continue;
            }
            if metadata.is_dir() && !plugin_dir_has_entrypoint(&target) {
                continue;
            }
            let key = target.to_string_lossy().to_string();
            apply_add(
                &mut ops,
                key,
                json!({"type": "local", "path": target.to_string_lossy()}),
                json!({}),
            );
        }
    }

    for entry in stark_config::document::load_documents(&harness, None) {
        let document_dir = std::path::Path::new(&entry.source)
            .parent()
            .map(std::path::Path::to_path_buf);
        // Upstream normalize order: legacy `plugin` entries first,
        // then native `plugins`.
        let mut specs: Vec<Value> = Vec::new();
        if let Some(legacy) = entry.value.get("plugin").and_then(Value::as_array) {
            specs.extend(legacy.iter().cloned());
        }
        if let Some(plugins) = entry.value.get("plugins").and_then(Value::as_array) {
            specs.extend(plugins.iter().cloned());
        }
        for spec in specs {
            // (raw target, is_tuple_form, configured options)
            let (raw, from_tuple, spec_options) = match &spec {
                Value::String(text) => (text.clone(), false, json!({})),
                Value::Array(items) => match items.first().and_then(Value::as_str) {
                    Some(target) => (
                        target.to_string(),
                        true,
                        items.get(1).cloned().unwrap_or_else(|| json!({})),
                    ),
                    None => continue,
                },
                Value::Object(object) => match object.get("package").and_then(Value::as_str) {
                    Some(target) => (
                        target.to_string(),
                        false,
                        object.get("options").cloned().unwrap_or_else(|| json!({})),
                    ),
                    None => continue,
                },
                _ => continue,
            };
            // Selector specs enable/disable by plugin ID upstream;
            // with no loaded external plugins they are no-ops here.
            if raw == "*" || raw.ends_with(".*") {
                continue;
            }
            let (remove, target) = if from_tuple {
                (false, raw.clone())
            } else {
                match raw.strip_prefix('-') {
                    Some(rest) if !rest.is_empty() => (true, rest.to_string()),
                    Some(_) => continue,
                    None => (false, raw.clone()),
                }
            };
            if target == "*" || target.ends_with(".*") {
                continue;
            }
            // Resolve configured targets like upstream scan().
            let resolved: String = if target.starts_with("file://") {
                file_url_to_path(&target)
            } else if target.starts_with("./") || target.starts_with("../") {
                let base = document_dir.clone().unwrap_or_else(|| harness.clone());
                normalize_plugin_path(base.join(&target))
                    .to_string_lossy()
                    .to_string()
            } else {
                target.clone()
            };
            if remove {
                apply_remove(&mut ops, &resolved);
                continue;
            }
            let target_path = std::path::Path::new(&resolved);
            let is_absolute = target_path.is_absolute();
            if is_absolute && target_path.is_file() {
                // Upstream drops configured absolute files (a plugin
                // path must be a directory) with a warning.
                tracing::warn!("configured plugin path must be a directory: {resolved}");
                continue;
            }
            if is_absolute {
                apply_add(
                    &mut ops,
                    resolved.clone(),
                    json!({"type": "local", "path": resolved}),
                    spec_options,
                );
            } else {
                apply_add(
                    &mut ops,
                    resolved.clone(),
                    json!({"type": "package", "target": resolved}),
                    spec_options,
                );
            }
        }
    }

    // Unregister/cleanup generations no longer enabled (config
    // `-target` or removal): their tools must stop dispatching.
    let active_keys: std::collections::HashSet<String> = ops
        .iter()
        .filter(|(_, _, enabled, _)| *enabled)
        .filter_map(|(_, source, _, _)| {
            if source["type"] == "local" {
                source["path"].as_str().map(str::to_string)
            } else {
                source["target"].as_str().map(str::to_string)
            }
        })
        .collect();
    stark_js_host::retain_loaded(&active_keys, &harness);
    let mut seen_ids: std::collections::HashSet<String> = [
        stark_core::plugins::HOME_MEMORY_PLUGIN_ID,
        stark_core::plugins::GOAL_PLUGIN_ID,
    ]
    .iter()
    .map(|id| id.to_string())
    .collect();
    ops.into_iter()
        .filter(|(_, _, enabled, _)| *enabled)
        .map(|(_, source, _, options)| {
            if source["type"] != "local" {
                let target_spec = source["target"].as_str().unwrap_or_default().to_string();
                let cache_root = harness.join(".deep_agents").join("cache");
                // During an update the previous generation keeps
                // serving (upstream supervisor retention) flagged
                // `updating`; otherwise install, then auto-update
                // following specs that are outdated (upstream
                // supervisor cycle, compressed to inventory time).
                let updating = crate::npm_cache::is_updating(&cache_root, &target_spec);
                let installed = if updating {
                    Ok(crate::npm_cache::resolve(&cache_root, &target_spec))
                } else {
                    match crate::npm_cache::add(&cache_root, &target_spec) {
                        Err(error) => Err(error),
                        Ok(mut pkg) => {
                            if crate::npm_cache::follows(&cache_root, &target_spec)
                                && crate::npm_cache::check(&cache_root, &target_spec) == Ok(true)
                                && let Ok(updated) =
                                    crate::npm_cache::update(&cache_root, &target_spec)
                            {
                                pkg = updated;
                            }
                            Ok(pkg)
                        }
                    }
                };
                return match installed {
                    Err(error) => discovered_plugin_failed(source, &error),
                    Ok(pkg) => {
                        let pkg_dir = std::path::PathBuf::from(&pkg.directory);
                        let mut source_out = source.clone();
                        if let Some(version) = &pkg.version {
                            source_out["version"] = json!(version);
                        }
                        if updating {
                            source_out["updating"] = json!(true);
                        }
                        let Some(_entrypoint) = stark_js_host::resolve_server_entrypoint(&pkg_dir)
                        else {
                            if let Some(manifest) = stark_js_host::find_gui_manifest(&pkg_dir)
                                && let Some(bundle) = stark_js_host::make_gui_bundle(
                                    &pkg_dir,
                                    &manifest,
                                    &pkg.name,
                                    &options,
                                    &[],
                                )
                            {
                                if !seen_ids.insert(pkg.name.clone()) {
                                    return duplicate_plugin_failed(source, &pkg.name);
                                }
                                stark_js_host::register_gui_bundle(&pkg.name, bundle.clone());
                                return json!({
                                    "id": pkg.name,
                                    "source": source_out,
                                    "features": stark_js_host::entrypoint_features(
                                        &pkg_dir,
                                        Some(&bundle),
                                        false,
                                    ),
                                    "state": {"status": "active"},
                                });
                            }
                            return discovered_plugin_failed(
                                source,
                                &format!("Plugin entrypoint not found: {target_spec}"),
                            );
                        };
                        let load_from = |dir: &std::path::Path,
                                         options: Value|
                         -> Result<Arc<stark_js_host::LoadedPlugin>, String> {
                            let entrypoint =
                                stark_js_host::resolve_server_entrypoint(dir).ok_or_else(|| {
                                    format!("Plugin entrypoint not found: {target_spec}")
                                })?;
                            stark_js_host::load_cached(stark_js_host::LocalTarget {
                                source_key: target_spec.clone(),
                                entrypoint,
                                directory: dir.to_path_buf(),
                                location_directory: harness.to_string_lossy().to_string(),
                                options,
                                storage_dir: harness
                                    .join(".deep_agents")
                                    .join("plugin-storage"),
                            })
                        };
                        let loaded = match load_from(&pkg_dir, options.clone()) {
                            Ok(loaded) => Ok(loaded),
                            Err(error) => {
                                // Upstream supervisor rejects a newly
                                // installed broken generation so the
                                // previous one loads instead.
                                let rejected = !updating
                                    && pkg.version.is_some()
                                    && crate::npm_cache::reject(
                                        &cache_root,
                                        &target_spec,
                                        pkg.version.as_deref().unwrap_or_default(),
                                    );
                                if rejected {
                                    let previous =
                                        crate::npm_cache::resolve(&cache_root, &target_spec);
                                    let previous_dir =
                                        std::path::PathBuf::from(&previous.directory);
                                    if previous_dir != pkg_dir {
                                        load_from(&previous_dir, options.clone())
                                            .map_err(|_| error.clone())
                                    } else {
                                        Err(error)
                                    }
                                } else {
                                    Err(error)
                                }
                            }
                        };
                        match loaded {
                            Ok(loaded) => {
                                if !seen_ids.insert(loaded.id.clone()) {
                                    return duplicate_plugin_failed(source, &loaded.id);
                                }
                                stark_js_host::activate(&loaded);
                                json!({
                                    "id": loaded.id,
                                    "source": source_out,
                                    "features": stark_js_host::entrypoint_features(
                                        &pkg_dir,
                                        loaded.gui.as_ref(),
                                        true,
                                    ),
                                    "state": {"status": "active"},
                                })
                            }
                            Err(error) => discovered_plugin_failed(source, &error),
                        }
                    }
                };
            }
            let path = source["path"].as_str().unwrap_or_default().to_string();
            let source_path = std::path::Path::new(&path);
            let Some(entrypoint) = stark_js_host::resolve_server_entrypoint(source_path) else {
                // GUI-only plugin (upstream loads it active with its
                // package id and no server part).
                if let Some(manifest) = stark_js_host::find_gui_manifest(source_path) {
                    let id = stark_js_host::package_id_for_dir(source_path);
                    if let Some(bundle) =
                        stark_js_host::make_gui_bundle(source_path, &manifest, &id, &options, &[])
                    {
                        if !seen_ids.insert(id.clone()) {
                            return duplicate_plugin_failed(source, &id);
                        }
                        stark_js_host::register_gui_bundle(&id, bundle.clone());
                        return json!({
                            "id": id,
                            "source": source,
                            "features": stark_js_host::entrypoint_features(
                                source_path,
                                Some(&bundle),
                                false,
                            ),
                            "state": {"status": "active"},
                        });
                    }
                }
                return discovered_plugin_failed(
                    source,
                    &format!("Plugin entrypoint not found: {path}"),
                );
            };
            let directory = entrypoint
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| source_path.to_path_buf());
            let target = stark_js_host::LocalTarget {
                source_key: path.clone(),
                entrypoint,
                directory,
                location_directory: harness.to_string_lossy().to_string(),
                options,
                storage_dir: harness.join(".deep_agents").join("plugin-storage"),
            };
            match stark_js_host::load_cached(target) {
                Ok(loaded) => {
                    if !seen_ids.insert(loaded.id.clone()) {
                        return duplicate_plugin_failed(source, &loaded.id);
                    }
                    stark_js_host::activate(&loaded);
                    json!({
                        "id": loaded.id,
                        "source": source,
                        "features": stark_js_host::entrypoint_features(
                            source_path,
                            loaded.gui.as_ref(),
                            true,
                        ),
                        "state": {"status": "active"},
                    })
                }
                Err(error) => discovered_plugin_failed(source, &error),
            }
        })
        .collect()
}

fn plugin_package_targets(inventory: &[Value]) -> Vec<String> {
    inventory
        .iter()
        .filter_map(|plugin| {
            (plugin["source"]["type"] == "package")
                .then(|| plugin["source"]["target"].as_str().map(str::to_string))
                .flatten()
        })
        .collect()
}

/// `GET /api/plugin` (upstream `plugin.list`).
pub(crate) async fn plugin_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    plugin_envelope(&state, &query, Value::Array(inventory))
}

/// `GET /api/plugin/gui` (upstream `plugin.gui`): serves the GUI
/// bundle of an activated local plugin with a `plugin.toml`
/// manifest; anything else 404s with the upstream not-found shape.
pub(crate) async fn plugin_gui_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(id) = query.get("id") else {
        return bad_request("id is required".to_string()).into_response();
    };
    let (directory, project) = match plugin_location(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    // Loading the inventory activates local plugins (cached), so a
    // GUI bundle exists exactly when the plugin lists active.
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    let listed_active = inventory
        .iter()
        .any(|plugin| plugin["id"] == *id && plugin["state"]["status"] == "active");
    if listed_active && let Some(bundle) = stark_js_host::lookup_gui_bundle(id) {
        return Json(json!({
            "location": {"directory": directory, "project": project},
            "data": {
                "directory": bundle.directory,
                "manifest": bundle.manifest,
                "revision": bundle.revision,
                "options": bundle.options,
            },
        }))
        .into_response();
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

/// `POST /api/plugin/check` (upstream `plugin.check`): a named
/// target must be a package in the current inventory (validated
/// before any registry query); outdated/updating flags merge
/// into package sources.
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
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    if let Some(target) = &target
        && !plugin_package_targets(&inventory).contains(target)
    {
        return invalid_request(
            format!("Plugin package is not in the current server inventory: {target}"),
            Some("target"),
        );
    }
    let harness = state.harness_root.clone();
    let check_target = target.clone();
    let inventory = tokio::task::spawn_blocking(move || {
        let mut inventory = inventory;
        let cache_root = harness.join(".deep_agents").join("cache");
        let targets_to_check: Vec<String> = match &check_target {
            Some(target) => vec![target.clone()],
            None => plugin_package_targets(&inventory),
        };
        for package_target in targets_to_check {
            let outdated = crate::npm_cache::check(&cache_root, &package_target) == Ok(true);
            let updating = crate::npm_cache::is_updating(&cache_root, &package_target);
            if !outdated && !updating {
                continue;
            }
            for plugin in inventory.iter_mut() {
                if plugin["source"]["type"] == "package"
                    && plugin["source"]["target"] == package_target
                {
                    if outdated {
                        plugin["source"]["outdated"] = json!(true);
                    }
                    if updating {
                        plugin["source"]["updating"] = json!(true);
                    }
                }
            }
        }
        inventory
    })
    .await
    .unwrap_or_default();
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": Value::Array(inventory),
    }))
    .into_response()
}

/// `POST /api/plugin/update` (upstream `plugin.update`): payload
/// decode, then location resolution, then the unknown-target
/// check; known package targets reinstall via the npm cache
/// (failures aggregated as unavailable); an empty target list is
/// a no-op 204 once location resolves.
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
    let harness = state.harness_root.clone();
    let inventory = tokio::task::spawn_blocking(move || plugin_inventory_harness(&harness))
        .await
        .unwrap_or_default();
    let known = plugin_package_targets(&inventory);
    let unknown: Vec<String> = targets
        .iter()
        .filter(|target| !known.contains(*target))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return invalid_request(
            format!(
                "Plugin packages are not in the current server inventory: {}",
                unknown.join(", ")
            ),
            Some("targets"),
        );
    }
    if !targets.is_empty() {
        let cache_root = state.harness_root.join(".deep_agents").join("cache");
        let results = tokio::task::spawn_blocking(move || {
            targets
                .iter()
                .map(|target| {
                    (
                        target.clone(),
                        crate::npm_cache::update(&cache_root, target),
                    )
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let failures = results
            .iter()
            .filter_map(|(target, result)| {
                result
                    .as_ref()
                    .err()
                    .map(|error| format!("{target}: {error}"))
            })
            .collect::<Vec<_>>()
            .join("; ");
        if !failures.is_empty() {
            return service_unavailable(
                format!("Failed to update plugin packages: {failures}"),
                "plugin",
            );
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Upstream realtime engines (`packages/ai/src/experimental/
/// realtime.ts`): protocol id -> (engine provider, transports).
fn voice_engine(protocol: &str) -> Option<(&'static str, &'static [&'static str])> {
    match protocol {
        "openai-live" => Some(("openai", &["webrtc"])),
        "openai-realtime" => Some(("openai", &["webrtc", "websocket"])),
        "xai-realtime" => Some(("xai", &["websocket"])),
        "gemini-live" => Some(("google", &["websocket"])),
        _ => None,
    }
}

/// One models.dev voice entry (upstream `VoiceModel`): a realtime
/// model that answers in speech and calls tools.
#[derive(Clone, Debug, Default)]
struct VoiceCatalog {
    voices: std::collections::HashMap<String, Vec<VoiceCatalogEntry>>,
    /// Provider-level base URLs (`api` field) from the catalog,
    /// used as the hosted-access endpoint fallback.
    provider_api: std::collections::HashMap<String, String>,
}

impl VoiceCatalog {
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.voices.is_empty()
    }
}

#[derive(Clone, Debug)]
struct VoiceCatalogEntry {
    id: String,
    name: String,
    api: String,
    release_date: String,
}

fn parse_voice_catalog(text: &str) -> VoiceCatalog {
    let mut catalog = VoiceCatalog::default();
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return catalog;
    };
    let Some(providers) = root.as_object() else {
        return catalog;
    };
    for (provider_id, provider) in providers {
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        let mut voices = Vec::new();
        for (model_key, model) in models {
            if model.get("type").and_then(Value::as_str) != Some("realtime") {
                continue;
            }
            if model.get("status").and_then(Value::as_str) == Some("deprecated") {
                continue;
            }
            let speaks = model
                .get("modalities")
                .and_then(|modalities| modalities.get("output"))
                .and_then(Value::as_array)
                .is_some_and(|outputs| {
                    outputs
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|output| output.starts_with("audio"))
                });
            let tools = model
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("tools"))
                .and_then(|tools| tools.get("supported"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !speaks || !tools {
                continue;
            }
            let api = match model.get("api") {
                Some(Value::Object(api)) => api.keys().next().cloned(),
                Some(Value::String(api)) => Some(api.clone()),
                _ => None,
            };
            let Some(api) = api else {
                continue;
            };
            let id = model
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(model_key)
                .to_string();
            let name = model
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id.as_str())
                .to_string();
            voices.push(VoiceCatalogEntry {
                id,
                name,
                api,
                release_date: model
                    .get("release_date")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        if let Some(api) = provider
            .get("api")
            .and_then(Value::as_str)
            .filter(|api| !api.is_empty())
        {
            catalog
                .provider_api
                .insert(provider_id.clone(), api.to_string());
        }
        if !voices.is_empty() {
            catalog.voices.insert(provider_id.clone(), voices);
        }
    }
    catalog
}

fn models_dev_source() -> String {
    match std::env::var("STARK_MODELS_DEV_URL") {
        Ok(source) if !source.trim().is_empty() => source.trim().trim_end_matches('/').to_string(),
        _ => "https://models.opencode.ai".to_string(),
    }
}

const VOICE_CATALOG_TTL_MS: i64 = 5 * 60 * 1000;
const VOICE_CATALOG_PATH: &str = "/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech&include=openai-codex,openai-chatgpt";
const VOICE_CATALOG_DEFAULT_SOURCE: &str = "https://models.opencode.ai";

const VOICE_CATALOG_VERSION: &str = "stark-catalog-v1";

fn catalog_cache_files(
    cache_dir: &std::path::Path,
    source: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    if source == VOICE_CATALOG_DEFAULT_SOURCE {
        (
            cache_dir.join("catalog.json"),
            cache_dir.join("catalog.meta.json"),
        )
    } else {
        let digest = stark_store::blob_hash(source.as_bytes());
        let suffix = &digest[..12];
        (
            cache_dir.join(format!("catalog-{suffix}.json")),
            cache_dir.join(format!("catalog-{suffix}.meta.json")),
        )
    }
}

/// A fetched body is cache-worthy only when it decodes to a JSON
/// object holding at least one provider object (upstream rejects
/// non-object/empty catalogs and keeps the previous cache).
fn catalog_body_plausible(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|value| {
        value
            .as_object()
            .is_some_and(|root| root.values().any(|entry| entry.is_object()))
    })
}

/// Loads the models.dev voice catalog with upstream's 5-minute
/// file cache semantics (etag revalidation, stale-on-error). The
/// upstream service also refreshes in the background and serves
/// stale while refreshing; Stark refreshes synchronously on
/// expiry and falls back to the stale body on fetch failure.
async fn load_voice_catalog(harness: &std::path::Path) -> VoiceCatalog {
    let cache_dir = harness
        .join(".deep_agents")
        .join("cache")
        .join("models-dev");
    let (body_path, meta_path) = catalog_cache_files(&cache_dir, &models_dev_source());
    let read_cache =
        |body_path: &std::path::Path| -> Option<String> { std::fs::read_to_string(body_path).ok() };
    let meta: Option<Value> = std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(|meta: &Value| {
            meta.get("version").and_then(Value::as_str) == Some(VOICE_CATALOG_VERSION)
        });
    let fresh = meta
        .as_ref()
        .and_then(|meta| meta.get("updatedAt"))
        .and_then(Value::as_i64)
        .is_some_and(|updated_at| {
            chrono::Utc::now().timestamp_millis() - updated_at < VOICE_CATALOG_TTL_MS
        })
        && body_path.is_file();
    if fresh && let Some(text) = read_cache(&body_path) {
        return parse_voice_catalog(&text);
    }
    // Etag is only sent when a digest backs an existing body
    // (upstream); a meta without a body must refetch unconditionally.
    let etag = if body_path.is_file()
        && meta
            .as_ref()
            .and_then(|meta| meta.get("digest"))
            .and_then(Value::as_str)
            .is_some_and(|digest| !digest.is_empty())
    {
        meta.as_ref()
            .and_then(|meta| meta.get("etag"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    if body_path.is_file() {
        // Stale body present: serve it now, refresh in the
        // background (single-flight, throttled while failing;
        // upstream ModelsDev serves stale while refreshing and
        // only a cold cache awaits the fetch).
        static LAST_REFRESH: std::sync::Mutex<Option<std::time::Instant>> =
            std::sync::Mutex::new(None);
        let should_spawn = {
            let mut last = LAST_REFRESH
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let due = last.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(60));
            if due {
                *last = Some(std::time::Instant::now());
            }
            due
        };
        if should_spawn {
            let dir = cache_dir.clone();
            let body = body_path.clone();
            let meta_file = meta_path.clone();
            let etag = etag.clone();
            tokio::spawn(async move {
                let _ = refresh_catalog_cache(&dir, &body, &meta_file, etag.as_deref()).await;
            });
        }
        return read_cache(&body_path)
            .map(|text| parse_voice_catalog(&text))
            .unwrap_or_default();
    }
    match refresh_catalog_cache(&cache_dir, &body_path, &meta_path, etag.as_deref()).await {
        Ok(Some(text)) => parse_voice_catalog(&text),
        Ok(None) => read_cache(&body_path)
            .map(|text| parse_voice_catalog(&text))
            .unwrap_or_default(),
        Err(_) => read_cache(&body_path)
            .map(|text| parse_voice_catalog(&text))
            .unwrap_or_default(),
    }
}

async fn refresh_catalog_cache(
    cache_dir: &std::path::Path,
    body_path: &std::path::Path,
    meta_path: &std::path::Path,
    etag: Option<&str>,
) -> Result<Option<String>, String> {
    // Single-flight: concurrent refreshers serialize (upstream
    // Semaphore(1) around refresh).
    static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = REFRESH_LOCK.lock().await;
    match fetch_voice_catalog(etag).await? {
        Some((text, new_etag)) => {
            if !catalog_body_plausible(&text) {
                return Err("implausible catalog body".to_string());
            }
            let _ = std::fs::create_dir_all(cache_dir);
            let _ = std::fs::write(body_path, &text);
            let _ = std::fs::write(
                meta_path,
                json!({
                    "updatedAt": chrono::Utc::now().timestamp_millis(),
                    "etag": new_etag,
                    "digest": stark_store::blob_hash(text.as_bytes()),
                    "version": VOICE_CATALOG_VERSION,
                })
                .to_string(),
            );
            Ok(Some(text))
        }
        None => {
            // 304: refresh the timestamp only (digest/version kept).
            let _ = std::fs::create_dir_all(cache_dir);
            let previous: Option<Value> = std::fs::read_to_string(meta_path)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok());
            let _ = std::fs::write(
                meta_path,
                json!({
                    "updatedAt": chrono::Utc::now().timestamp_millis(),
                    "etag": etag,
                    "digest": previous
                        .as_ref()
                        .and_then(|meta| meta.get("digest"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    "version": VOICE_CATALOG_VERSION,
                })
                .to_string(),
            );
            Ok(None)
        }
    }
}

async fn fetch_voice_catalog(
    etag: Option<&str>,
) -> Result<Option<(String, Option<String>)>, String> {
    let source = models_dev_source();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let fetch_path =
        |client: reqwest::Client, source: String, path: String, etag: Option<String>| async move {
            let mut request = client
                .get(format!("{source}{path}"))
                .header("User-Agent", format!("stark/{}", env!("CARGO_PKG_VERSION")));
            if let Some(etag) = etag {
                request = request.header("If-None-Match", etag);
            }
            let response = request.send().await.map_err(|error| error.to_string())?;
            let status = response.status();
            if status.as_u16() == 304 {
                return Ok::<Option<(String, Option<String>)>, String>(None);
            }
            if !status.is_success() {
                return Err(format!("HTTP {status}"));
            }
            let new_etag = response
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let text = response.text().await.map_err(|error| error.to_string())?;
            Ok(Some((text, new_etag)))
        };
    let result = fetch_path(
        client.clone(),
        source.clone(),
        VOICE_CATALOG_PATH.to_string(),
        etag.map(str::to_string),
    )
    .await;
    match result {
        Err(_) if source != VOICE_CATALOG_DEFAULT_SOURCE => {
            // Custom mirrors may only serve the v1 catalog (404).
            fetch_path(client, source, "/api.json".to_string(), None).await
        }
        other => other,
    }
}

struct CustomVoiceOffer {
    provider_id: String,
    model_key: String,
    spec_id: String,
    display_name: String,
    protocol: String,
    transports: Vec<String>,
    has_direct: bool,
    available_as_custom: bool,
}

/// Custom realtime models configured via model `settings.realtime`
/// whose protocol names a known engine (upstream's custom section
/// inputs). Transports intersect with the engine's; entries with
/// an empty intersection stay for builtin matching (offered
/// unavailable there) but drop from the custom section.
fn collect_custom_voice_offers(state: &ServerState) -> Vec<CustomVoiceOffer> {
    let file = state.config.providers();
    let mut offers = Vec::new();
    for (provider_id, provider) in &file.providers {
        for (model_key, spec) in &provider.models {
            let Some(settings) = spec.settings.as_ref() else {
                continue;
            };
            let Some(realtime) = settings.get("realtime").filter(|value| value.is_object()) else {
                continue;
            };
            let Some(protocol) = realtime
                .get("protocol")
                .and_then(Value::as_str)
                .filter(|protocol| !protocol.is_empty())
            else {
                continue;
            };
            let Some((engine_provider, engine_transports)) = voice_engine(protocol) else {
                continue;
            };
            let configured: Vec<String> = realtime
                .get("transports")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let transports: Vec<String> = if configured.is_empty() {
                engine_transports
                    .iter()
                    .map(|kind| kind.to_string())
                    .collect()
            } else {
                configured
                    .into_iter()
                    .filter(|kind| engine_transports.contains(&kind.as_str()))
                    .collect()
            };
            let auth_none = realtime.get("auth").and_then(Value::as_str) == Some("none");
            let has_direct = auth_none
                || settings
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .is_some_and(|key| !key.is_empty());
            let has_endpoint = provider_id == engine_provider
                || settings
                    .get("baseURL")
                    .and_then(Value::as_str)
                    .is_some_and(|url| !url.is_empty())
                || !provider.base_url.trim().is_empty();
            let has_credential = has_direct || !state.config.resolve_key(provider_id).is_empty();
            offers.push(CustomVoiceOffer {
                provider_id: provider_id.clone(),
                model_key: model_key.clone(),
                spec_id: if spec.id.is_empty() {
                    model_key.clone()
                } else {
                    spec.id.clone()
                },
                display_name: if spec.label.is_empty() {
                    model_key.clone()
                } else {
                    spec.label.clone()
                },
                protocol: protocol.to_string(),
                transports,
                has_direct,
                available_as_custom: has_endpoint && has_credential,
            });
        }
    }
    offers
}

fn voice_engine_api(protocol: &str) -> &'static str {
    match protocol {
        "openai-live" => "live",
        "openai-realtime" => "realtime",
        "xai-realtime" => "realtime",
        "gemini-live" => "bidi-generate-content",
        _ => "",
    }
}

const VOICE_ENGINE_PROTOCOLS: &[&str] = &[
    "openai-live",
    "openai-realtime",
    "xai-realtime",
    "gemini-live",
];

/// Voice model offers (upstream `Voice.models` / `offered()`):
/// available customs first, then builtin engine offers, then
/// unavailable customs. The matched pool is catalog voices (each
/// optionally backed by a configured custom spec): with a
/// credential or any direct-access matched custom, every voice
/// lists (matched customs available via direct access, catalog
/// pool entries available only via the connection); with neither,
/// voices list unavailable newest-first. Hosted GPT-Live
/// matched customs beyond the provider switch are catalog-derived
/// models Stark does not have, so hosted offers reduce to
/// opencode-provider voices/customs.
async fn voice_models(state: &ServerState) -> Vec<Value> {
    let catalog = load_voice_catalog(&state.harness_root).await;
    let customs = collect_custom_voice_offers(state);
    let mut used: std::collections::HashSet<(String, String)> = Default::default();
    let mut builtin_offers: Vec<Value> = Vec::new();
    for protocol in VOICE_ENGINE_PROTOCOLS {
        let Some((engine_provider, engine_transports)) = voice_engine(protocol) else {
            continue;
        };
        let api = voice_engine_api(protocol);
        let mut provider = engine_provider.to_string();
        let mut found = !state.config.resolve_key(engine_provider).is_empty();
        if !found && *protocol == "openai-live" && !state.config.resolve_key("opencode").is_empty()
        {
            provider = "opencode".to_string();
            found = true;
        }
        let voices: Vec<&VoiceCatalogEntry> = catalog
            .voices
            .get(&provider)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry.api == api)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Matched pool: every catalog voice (newest first, upstream
        // available-list order), backed by its configured custom
        // spec when one exists by canonical id.
        let mut pool: Vec<(&VoiceCatalogEntry, Option<&CustomVoiceOffer>)> = voices
            .iter()
            .map(|voice| {
                let custom = customs.iter().find(|custom| {
                    custom.provider_id == provider
                        && custom.spec_id == voice.id
                        && !used.contains(&(custom.provider_id.clone(), custom.model_key.clone()))
                });
                (*voice, custom)
            })
            .collect();
        pool.sort_by(|a, b| b.0.release_date.cmp(&a.0.release_date));
        let configured = pool
            .iter()
            .any(|(_, custom)| custom.is_some_and(|custom| custom.has_direct));
        if !found && !configured {
            for (voice, _) in &pool {
                builtin_offers.push(json!({
                    "model": voice.id,
                    "name": voice.name,
                    "engine": protocol,
                    "provider": provider,
                    "transports": engine_transports,
                    "available": false,
                }));
            }
        } else {
            for (voice, custom) in pool {
                match custom {
                    Some(custom) => {
                        used.insert((custom.provider_id.clone(), custom.model_key.clone()));
                        let available =
                            !custom.transports.is_empty() && (found || custom.has_direct);
                        builtin_offers.push(json!({
                            "model": custom.model_key,
                            "name": custom.display_name,
                            "engine": protocol,
                            "provider": provider,
                            "transports": custom.transports,
                            "available": available,
                        }));
                    }
                    None => {
                        builtin_offers.push(json!({
                            "model": voice.id,
                            "name": voice.name,
                            "engine": protocol,
                            "provider": provider,
                            "transports": engine_transports,
                            "available": found,
                        }));
                    }
                }
            }
        }
    }
    let mut available_custom: Vec<Value> = Vec::new();
    let mut unavailable_custom: Vec<Value> = Vec::new();
    for custom in customs.iter().filter(|custom| {
        !used.contains(&(custom.provider_id.clone(), custom.model_key.clone()))
            && !custom.transports.is_empty()
    }) {
        let info = json!({
            "model": format!("{}/{}", custom.provider_id, custom.model_key),
            "name": custom.display_name,
            "engine": custom.protocol,
            "provider": custom.provider_id,
            "transports": custom.transports,
            "available": custom.available_as_custom,
        });
        if custom.available_as_custom {
            available_custom.push(info);
        } else {
            unavailable_custom.push(info);
        }
    }
    available_custom.extend(builtin_offers);
    available_custom.extend(unavailable_custom);
    available_custom
}

enum VoiceConnectError {
    Invalid(String),
    Unavailable(String),
}

fn voice_setting_str(settings: &Value, key: &str) -> Option<String> {
    settings
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn normalize_voice_base(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

fn voice_ws_base(url: &str) -> String {
    let base = normalize_voice_base(url);
    if base.len() >= 4 && base[..4].eq_ignore_ascii_case("http") {
        format!("ws{}", &base[4..])
    } else {
        base
    }
}

fn voice_engine_base(engine_provider: &str, configured: Option<&str>) -> String {
    match configured {
        Some(url) => normalize_voice_base(url),
        None => match engine_provider {
            "xai" => "https://api.x.ai/v1".to_string(),
            "google" => "https://generativelanguage.googleapis.com/v1beta".to_string(),
            _ => "https://api.openai.com/v1".to_string(),
        },
    }
}

fn voice_direct_ws(
    route: &str,
    url: String,
    auth: &str,
    api_key: Option<&str>,
) -> Result<Value, VoiceConnectError> {
    let token = if auth == "none" {
        String::new()
    } else {
        api_key.unwrap_or_default().to_string()
    };
    if auth == "direct" && token.is_empty() {
        return Err(VoiceConnectError::Invalid(format!(
            "{route} direct auth requires an API key"
        )));
    }
    let expires_at = (chrono::Utc::now().timestamp_millis() + 3_600_000) / 1000;
    Ok(json!({
        "type": "websocket",
        "url": url,
        "token": token,
        "expiresAt": expires_at,
    }))
}

fn realtime_ws_url(base: &str, model: &str) -> String {
    format!(
        "{}/realtime?model={}",
        voice_ws_base(base),
        urlencoding(model)
    )
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Upstream `providerErrorMessage` (`ai/src/provider-error.ts`):
/// extracts a human message from common error body layouts in
/// priority order; only non-whitespace strings qualify.
fn provider_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let non_blank = |candidate: Option<&Value>| -> Option<String> {
        candidate
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string)
    };
    let from_envelope = |envelope: &Value| -> Option<String> {
        non_blank(envelope.get("error").and_then(|error| error.get("message")))
    };
    if let Some(message) = from_envelope(&value) {
        return Some(message);
    }
    if let Some(first) = value.as_array().and_then(|items| items.first())
        && let Some(message) = from_envelope(first)
    {
        return Some(message);
    }
    if let Some(message) = non_blank(value.get("error")) {
        return Some(message);
    }
    for key in ["message", "Message", "detail"] {
        if let Some(message) = non_blank(value.get(key)) {
            return Some(message);
        }
    }
    if let Some(first) = value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        && let Some(message) = non_blank(first.get("message"))
    {
        return Some(message);
    }
    None
}

/// Upstream executor `providerMessage`: extracted message, else a
/// status fallback carrying the raw body (≤2000 chars) or, for
/// HTML/empty bodies, the request target.
fn provider_failure_message(status: u16, method: &str, url: &str, body: &str) -> String {
    let fallback = format!("Provider request failed with HTTP {status}");
    let text = body.trim();
    if let Some(message) = provider_error_message(text) {
        return message;
    }
    let lower = text.to_lowercase();
    if text.is_empty() || lower.starts_with("<!doctype") || lower.starts_with("<html") {
        let target = url.split(['?', '#']).next().unwrap_or(url).to_string();
        return format!("{fallback} ({method} {target})");
    }
    if text.len() > 2000 {
        format!(
            "{fallback}: {}…",
            text.chars().take(2000).collect::<String>()
        )
    } else {
        format!("{fallback}: {text}")
    }
}

fn aws_error_type(value: &Value) -> Vec<String> {
    match value.as_str() {
        Some(text) => {
            let without_suffix = text.split(':').next().unwrap_or(text);
            let without_namespace = match without_suffix.rsplit_once('#') {
                Some((_, shape)) => shape,
                None => without_suffix,
            };
            vec![without_namespace.to_string()]
        }
        None => Vec::new(),
    }
}

/// Upstream `providerCodes`: code fields across the known error
/// envelopes, lowercased.
fn provider_codes(raw: &str, message: &str) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    let push = |codes: &mut Vec<String>, value: Option<&Value>| {
        if let Some(text) = value.and_then(Value::as_str) {
            codes.push(text.to_lowercase());
        }
    };
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        let root = match &value {
            Value::Array(items) => items.first().cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let error = root.get("error");
        push(&mut codes, root.get("code"));
        codes.extend(
            aws_error_type(root.get("__type").unwrap_or(&Value::Null))
                .into_iter()
                .map(|c| c.to_lowercase()),
        );
        if let Some(code) = root.get("code") {
            codes.extend(aws_error_type(code).into_iter().map(|c| c.to_lowercase()));
        }
        push(&mut codes, root.get("error_type"));
        if let Some(error) = error {
            push(&mut codes, error.get("code"));
            push(&mut codes, error.get("type"));
            push(&mut codes, error.get("status"));
            push(&mut codes, error.get("error_type"));
            if let Some(details) = error.get("details").and_then(Value::as_array) {
                for detail in details {
                    push(&mut codes, detail.get("reason"));
                }
            }
            if let Some(inner) = error.get("innererror") {
                push(&mut codes, inner.get("code"));
            }
            if let Some(metadata) = error.get("metadata") {
                push(&mut codes, metadata.get("error_type"));
            }
        }
        if let Some(response_error) = root.get("response").and_then(|r| r.get("error")) {
            push(&mut codes, response_error.get("code"));
        }
        if let Some(response) = root.get("response") {
            push(&mut codes, response.get("error_type"));
        }
        if let Some(exception) = root.get("exception") {
            push(&mut codes, exception.get("type"));
        }
    }
    // Gateway code label: `prefix: [code] message`.
    if let Some((_, rest)) = message.split_once(": [")
        && let Some((label, _)) = rest.split_once(']')
    {
        codes.push(label.to_lowercase());
    }
    codes
}

fn voice_text_matches(patterns: &[&str], text: &str) -> bool {
    patterns.iter().any(|pattern| {
        regex::Regex::new(&format!("(?i){pattern}")).is_ok_and(|re| re.is_match(text))
    })
}

const CONTEXT_OVERFLOW_PATTERNS: &[&str] = &[
    "prompt is too long",
    "input is too long for (?:the )?(?:requested|selected) model",
    "too large for the model'?s configured input limit",
    "input tokens exceeds? the model'?s? context limit",
    "exceeded this model context window limit",
    "exceeds the context window",
    "exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\\d,]+ tokens?|\\s*\\([\\d,]+\\))",
    "input token count.*exceeds the maximum",
    "number of input tokens exceeds maximum length",
    "tokens in request more than max tokens allowed",
    "maximum prompt length is \\d+",
    "reduce the length of the messages",
    "requested input length \\d+ exceeds maximum input length",
    "maximum context length is \\d+ tokens",
    "exceeds (?:the )?maximum allowed input length of [\\d,]+ tokens?",
    "input(?: \\(\\d+ tokens\\))? is longer than the model'?s context length",
    "exceeds the limit of \\d+",
    "exceeds the available context size",
    "greater than the context length",
    "`inputs` tokens \\+ `max_new_tokens` must be <= \\d+",
    "context window exceeds limit",
    "context window exceeded",
    "exceeded model token limit",
    "context[_ ]length[_ ]exceeded",
    "context length is only \\d+ tokens",
    "input length.*exceeds.*context length",
    "prompt (?:too long|exceeds max length|超长)",
    "too large for model with \\d+ maximum context length",
    "prompt has [\\d,]+ tokens?, but the configured context size is [\\d,]+ tokens?",
    "model_context_window_exceeded",
    "range of input length should be",
    "too many tokens",
    "token limit exceeded",
];

const CONTEXT_OVERFLOW_EXCLUSIONS: &[&str] = &[
    "^(throttling error|service unavailable):",
    "rate limit",
    "too many requests",
    "\\brequest size exceeds the limit of\\b",
    "\\brequest bodies must be at most\\b",
    "max[_ ]tokens must be less than",
    "too many tokens(?: per day)?, please wait",
];

const PAYLOAD_PATTERNS: &[&str] = &[
    "request entity too large",
    "payload too large",
    "request too large",
    "\\bdecoded body exceeds \\d+ bytes\\b",
    "\\brequest bodies must be at most \\d+(?:\\.\\d+)?\\s*(?:b|bytes|kb|kib|mb|mib|gb|gib)\\b",
    "\\bmessage size \\(\\d+ bytes\\) exceeds [\\d.]+\\s*mb limit\\b",
    "\\brequest body(?: is)? too large\\b",
    "\\brequest size exceeds the limit of\\b",
    "\\bexceeds the body size limit\\b",
    "\\brequest exceeds the maximum (?:size|number of bytes)\\b",
    "\\buse a smaller request size\\b",
];

const MEDIA_LIMIT_PATTERNS: &[&str] = &[
    "\\btoo many (?:images?|pdfs?|videos?|audios?|media files?)\\b(?!\\s*(?:pages?|tokens?|pixels?|px|bytes?))",
    "\\btoo much media\\b",
    "\\b(?:image|pdf|video|audio) count exceeds (?:the )?(?:max(?:imum)?|limit)\\b",
    "\\brequest contains \\d+ (?:images?|pdfs?|videos?|audios?),?\\s*exceeding (?:the )?(?:max(?:imum)?|limit)\\b",
    "\\b(?:total )?number of (?:the )?(?:input )?(?:images?|pdfs?|videos?|audios?)\\b(?!\\s*(?:pages?|tokens?|pixels?|px|bytes?)).{0,20}\\bexceeds?\\b.{0,25}\\b(?:max(?:imum)?|limit)\\b",
    "\\bexceed(?:s|ed|ing) (?:the )?max(?:imum)? (?:allowed )?(?:number|count) of (?:images?|pdfs?|videos?|audios?)\\b(?!\\s*(?:pages?|tokens?|pixels?|px|bytes?))",
    "\\bat most \\d+ (?:new )?(?:image|pdf|video|audio)(?:s|\\(s\\))?\\b(?!\\s*(?:pixels?|px|mb|mib|kb|kib|gb|gib|bytes?|pages?|tokens?))",
    "\\b(?:images?|pdfs?|videos?|audios?) exceed(?:s|ed)? the api limit\\b",
    "\\ba request may include (?:one|\\d+) (?:images?|pdfs?|videos?|audios?)\\b",
];

const CONTENT_POLICY_TEXT: &str = "violating our usage policy|blocked by content filtering policy|content[-_\\s]?policy|rejected (?:as a result of our|by the) safety system|detected potentially unsafe or sensitive content|rejected in accordance with our terms of use|contains sensitive content";
// Upstream's lookbehind exclusions (token_/rate_ prefixes) are
// dropped: at the voice layer quota and rate-limit both classify
// non-rejected, so the distinction is unobservable here.
const QUOTA_TEXT: &str = "insufficient[-_\\s]?(?:quota|balance)|quota[-_\\s]?exceeded|budget exceeded|usage limit|limit exhausted|package has expired|plan does not yet include";
const RATE_LIMIT_TEXT: &str =
    "rate increased too quickly|rate[-_\\s]?limit|too[_\\s]?many[_\\s]?requests";
const AUTH_TEXT: &str = "incorrect api key provided";
const THINKING_SIGNATURE_TEXT: &str = "invalid \\W?signature\\W? in \\W?thinking\\W? block";
const SERVER_ERROR_TEXT: &str = "\\b(?:try again|(?:please |you can )?retry (?:the |this |your )?request|try (?:the |this |your )?request again|(?:currently |temporarily )?at capacity|overloaded|temporarily unavailable|service[-_\\s]?unavailable|(?:server|internal)[-_\\s]?error|server (?:is )?busy|provider returned (?:an )?error|resource[-_\\s]?exhausted|upstream (?:connect|connection|request)|request buffer limit while retrying upstream)\\b";

/// Upstream `classifyProviderFailure` reduced to the voice
/// layer's question: does this failure classify into a REJECTED
/// reason (InvalidRequest/ContextOverflow/PayloadTooLarge/
/// MediaLimit/InvalidReasoning/Unsupported-family) or not?
fn voice_failure_rejected(status: Option<u16>, message: &str, raw: &str) -> bool {
    let codes = provider_codes(raw, message);
    let has = |set: &[&str]| codes.iter().any(|code| set.contains(&code.as_str()));
    let text = format!("{message}\n{raw}");
    let client_scoped = status.is_none_or(|s| (400..500).contains(&s));
    let throttling = codes.iter().any(|code| code == "throttlingexception");
    let media_status = status.is_none_or(|s| s == 400 || s == 413 || s == 422);
    if media_status
        && !throttling
        && (has(&[
            "too_many_images",
            "too_many_videos",
            "too_many_pdfs",
            "too_many_audios",
        ]) || voice_text_matches(MEDIA_LIMIT_PATTERNS, &text))
    {
        return true;
    }
    if status != Some(429)
        && !throttling
        && (has(&["request_too_large", "user_request_timeout"])
            || voice_text_matches(PAYLOAD_PATTERNS, &text))
    {
        return true;
    }
    let overflow_text = !voice_text_matches(CONTEXT_OVERFLOW_EXCLUSIONS, &text)
        && (voice_text_matches(CONTEXT_OVERFLOW_PATTERNS, &text)
            || regex::Regex::new(r"(?i)^4(?:00|13)\s*(status code)?\s*\(no body\)")
                .is_ok_and(|re| re.is_match(message.trim())));
    if client_scoped
        && (has(&["context_length_exceeded", "model_context_window_exceeded"])
            || (status != Some(429) && !throttling && overflow_text))
    {
        return true;
    }
    if status == Some(413) {
        return true;
    }
    if client_scoped
        && status != Some(429)
        && voice_text_matches(&[THINKING_SIGNATURE_TEXT], message)
    {
        return true;
    }
    const CONTENT_POLICY_CODES: &[&str] = &[
        "content_filter",
        "content_moderation",
        "responsibleaipolicyviolation",
        "content_policy_violation",
        "image_content_policy_violation",
        "cyber_policy",
        "refusal",
        "datainspectionfailed",
        "moderation_blocked",
        "imagine:content-moderated",
        "safety",
        "prohibited_content",
        "blocklist",
        "image_safety",
        "content_blocked",
        "sensitive_words_detected",
    ];
    if has(CONTENT_POLICY_CODES)
        || (client_scoped && voice_text_matches(&[CONTENT_POLICY_TEXT], message))
    {
        return true;
    }
    const QUOTA_CODES: &[&str] = &[
        "insufficient_quota",
        "usage_not_included",
        "billing_error",
        "gousagelimiterror",
        "budgetlimiterror",
        "freeusagelimiterror",
        "freelimitgoactiveerror",
        "creditlimitexceeded",
    ];
    if status == Some(402)
        || has(QUOTA_CODES)
        || (status == Some(429) && voice_text_matches(&[QUOTA_TEXT], &text))
    {
        return false;
    }
    const AUTH_CODES: &[&str] = &[
        "authentication_error",
        "permission_error",
        "permission_denied",
        "api_key_invalid",
    ];
    if matches!(status, Some(401 | 403))
        || has(AUTH_CODES)
        || (status == Some(400) && voice_text_matches(&[AUTH_TEXT], &text))
    {
        return false;
    }
    if status == Some(429)
        || codes.iter().any(|code| {
            code.contains("rate_limit")
                || code == "too_many_requests"
                || code == "throttlingexception"
        })
        || voice_text_matches(&[RATE_LIMIT_TEXT], &text)
    {
        return false;
    }
    const SERVER_CODES: &[&str] = &[
        "api_error",
        "internal_error",
        "internalserverexception",
        "modelstreamerrorexception",
        "overloaded_error",
        "server_error",
        "server_is_overloaded",
        "slow_down",
        "serviceunavailableexception",
    ];
    if matches!(status, Some(408 | 409)) || status.is_some_and(|s| s >= 500) {
        return false;
    }
    const INVALID_REQUEST_CODES: &[&str] = &[
        "model_not_found",
        "invalid_prompt",
        "invalid_request",
        "invalid_request_error",
        "validationexception",
    ];
    let below_400 = status.is_none_or(|s| s < 400);
    if below_400
        && ((!has(INVALID_REQUEST_CODES) && voice_text_matches(&[SERVER_ERROR_TEXT], &text))
            || codes.iter().any(|code| {
                SERVER_CODES.contains(&code.as_str())
                    || code.contains("exhausted")
                    || code.contains("unavailable")
            }))
    {
        return false;
    }
    if has(INVALID_REQUEST_CODES) {
        return true;
    }
    status.is_some_and(|s| (400..500).contains(&s))
}

async fn voice_post(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    auth_header: Option<&str>,
    extra_headers: &Value,
    body: reqwest::Body,
    content_type: &str,
) -> Result<String, VoiceConnectError> {
    let mut request = client.post(url).header("content-type", content_type);
    if let Some(headers) = extra_headers.as_object() {
        for (key, value) in headers {
            if let Some(value) = value.as_str() {
                request = request.header(key.as_str(), value);
            }
        }
    }
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = match auth_header {
            Some(header) => request.header(header, key),
            None => request.bearer_auth(key),
        };
    }
    let response = request
        .body(body)
        .send()
        .await
        .map_err(|error| VoiceConnectError::Unavailable(error.to_string()))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| VoiceConnectError::Unavailable(error.to_string()))?;
    if status.is_success() {
        Ok(text)
    } else {
        let message = provider_failure_message(status.as_u16(), "POST", url, &text);
        if voice_failure_rejected(Some(status.as_u16()), &message, &text) {
            Err(VoiceConnectError::Invalid(message))
        } else {
            Err(VoiceConnectError::Unavailable(message))
        }
    }
}

fn voice_parse_json(text: &str, route: &str) -> Result<Value, VoiceConnectError> {
    serde_json::from_str(text).map_err(|_| {
        VoiceConnectError::Unavailable(format!("{route} returned an invalid response"))
    })
}

fn voice_multipart_body(sdp: &str, session_json: &str) -> (String, Vec<u8>) {
    let boundary = format!("----starkvoice{}", uuid::Uuid::new_v4().simple());
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"sdp\"\r\n\r\n{sdp}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"session\"\r\n\r\n{session_json}\r\n\
         --{boundary}--\r\n"
    );
    (
        format!("multipart/form-data; boundary={boundary}"),
        body.into_bytes(),
    )
}

/// `GET /api/experimental/voice/models` (upstream `voice.models`).
pub(crate) async fn voice_models_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    let models = voice_models(&state).await;
    let default = models
        .iter()
        .find(|model| model["available"] == true)
        .and_then(|model| model["model"].as_str().map(str::to_string));
    let mut data = json!({"models": models});
    if let Some(default) = default {
        data["default"] = json!(default);
    }
    Json(json!({"data": data})).into_response()
}

/// `POST /api/experimental/voice/session` (upstream
/// `voice.session`): validates against the offered models, then
/// brokers a realtime session with the engine's provider
/// (ephemeral-token, direct-WebSocket, WebRTC SDP exchange, or
/// Gemini auth-token flows mirroring upstream `Realtime.connect`).
pub(crate) async fn voice_session_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let Some(model) = request.get("model").and_then(Value::as_str) else {
        return bad_request("model must be a string".to_string()).into_response();
    };
    let Some(transport) = request.get("transport").and_then(Value::as_object) else {
        return bad_request("transport is required".to_string()).into_response();
    };
    let transport_type = transport
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(transport_type, "webrtc" | "websocket") {
        return bad_request("transport type must be webrtc or websocket".to_string())
            .into_response();
    }
    if transport_type == "webrtc" && transport.get("sdp").and_then(Value::as_str).is_none() {
        return bad_request("sdp is required for webrtc transport".to_string()).into_response();
    }
    if let Some(dcid) = transport.get("dcid")
        && !dcid.is_number()
    {
        return bad_request("dcid must be a number".to_string()).into_response();
    }
    if let Some(session) = request.get("session")
        && !session.is_object()
    {
        return bad_request("session must be an object".to_string()).into_response();
    }
    if let Err(response) = plugin_location(&state, &query) {
        return *response;
    }
    let models = voice_models(&state).await;
    let Some(offer) = models.iter().find(|item| item["model"] == model) else {
        let listed = models
            .iter()
            .filter_map(|item| item["model"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let listed = if listed.is_empty() {
            "none".to_string()
        } else {
            listed
        };
        return invalid_request(
            format!("Unsupported voice model: {model}. This server lists {listed}."),
            None,
        );
    };
    let transports: Vec<String> = offer["transports"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !transports.iter().any(|kind| kind == transport_type) {
        return invalid_request(
            format!("{model} only supports {} transport", transports.join(", ")),
            None,
        );
    }
    let provider = offer["provider"].as_str().unwrap_or_default().to_string();
    let engine = offer["engine"].as_str().unwrap_or_default().to_string();
    let (engine_provider, _) = voice_engine(&engine).unwrap_or_default();
    let Some((settings, upstream_model, realtime, is_custom)) =
        voice_offer_details(&state, &provider, model)
    else {
        return service_unavailable(
            format!("Voice model {model} is no longer configured"),
            &provider,
        );
    };
    let auth = realtime
        .get("auth")
        .and_then(Value::as_str)
        .filter(|auth| matches!(*auth, "ephemeral" | "none" | "direct"))
        .unwrap_or("ephemeral")
        .to_string();
    let catalog = load_voice_catalog(&state.harness_root).await;
    let configured_base = voice_setting_str(&settings, "baseURL")
        .or_else(|| provider_base_url(&state, &provider))
        .or_else(|| catalog.provider_api.get(&provider).cloned());
    if is_custom && provider != engine_provider && configured_base.is_none() {
        return service_unavailable(
            format!("Voice model {model} requires settings.baseURL on provider {provider}."),
            &provider,
        );
    }
    // Upstream resolveAccess: configured connection credential
    // first, model settings.apiKey only as fallback.
    let api_key: Option<String> = if auth == "none" {
        None
    } else {
        let resolved = state.config.resolve_key(&provider);
        (!resolved.is_empty())
            .then_some(resolved)
            .or_else(|| voice_setting_str(&settings, "apiKey"))
    };
    // Hosted (opencode) builtin access additionally requires a
    // configured endpoint (upstream sessionAccess returns no
    // access without one, surfacing as the GPT-Live message).
    let hosted_without_base = !is_custom && provider == "opencode" && configured_base.is_none();
    if (auth != "none" && api_key.is_none()) || hosted_without_base {
        if is_custom {
            return service_unavailable(
                format!(
                    "Voice needs an API key on the server for provider {provider} (or realtime.auth: \"none\" for keyless local endpoints)."
                ),
                &provider,
            );
        }
        let (message, service) = match engine.as_str() {
            "openai-live" => (
                "GPT-Live needs an OpenAI API key (a stored key or OPENAI_API_KEY) or an OpenCode Console connection on the server. ChatGPT sign-in can't start voice sessions.",
                engine_provider,
            ),
            "xai-realtime" => (
                "Voice needs an xAI API key on the server (a stored key or XAI_API_KEY).",
                engine_provider,
            ),
            "gemini-live" => (
                "Voice needs a Google API key on the server (a stored key, GEMINI_API_KEY, GOOGLE_GENERATIVE_AI_API_KEY, or GOOGLE_API_KEY).",
                engine_provider,
            ),
            _ => (
                "Voice needs an OpenAI API key on the server (a stored key or OPENAI_API_KEY). ChatGPT sign-in can't start voice sessions.",
                engine_provider,
            ),
        };
        return service_unavailable(message.to_string(), service);
    }
    let headers = spec_headers(&state, &provider, model)
        .or_else(|| settings.get("headers").cloned())
        .unwrap_or_else(|| json!({}));
    let base_url = voice_engine_base(engine_provider, configured_base.as_deref());
    let session = request.get("session").cloned().unwrap_or_else(|| json!({}));
    let sdp = transport
        .get("sdp")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let transport_value = match voice_connect(voice_connect_input(
        &engine,
        &upstream_model,
        api_key.as_deref(),
        &base_url,
        &headers,
        auth.as_str(),
        &session,
        &transport_value(&request),
        &sdp,
    ))
    .await
    {
        Ok(value) => value,
        Err(VoiceConnectError::Invalid(message)) => return invalid_request(message, None),
        Err(VoiceConnectError::Unavailable(message)) => {
            return service_unavailable(message, &provider);
        }
    };
    Json(json!({"data": {"transport": transport_value}})).into_response()
}

struct VoiceConnectInput {
    engine: String,
    upstream_model: String,
    api_key: Option<String>,
    base_url: String,
    headers: Value,
    auth: String,
    session: Value,
    transport: Value,
    sdp: String,
}

#[allow(clippy::too_many_arguments)]
fn voice_connect_input(
    engine: &str,
    upstream_model: &str,
    api_key: Option<&str>,
    base_url: &str,
    headers: &Value,
    auth: &str,
    session: &Value,
    transport: &Value,
    sdp: &str,
) -> VoiceConnectInput {
    VoiceConnectInput {
        engine: engine.to_string(),
        upstream_model: upstream_model.to_string(),
        api_key: api_key.map(str::to_string),
        base_url: base_url.to_string(),
        headers: headers.clone(),
        auth: auth.to_string(),
        session: session.clone(),
        transport: transport.clone(),
        sdp: sdp.to_string(),
    }
}

fn transport_value(request: &Value) -> Value {
    request
        .get("transport")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn provider_base_url(state: &ServerState, provider_id: &str) -> Option<String> {
    let file = state.config.providers();
    file.providers.get(provider_id).and_then(|provider| {
        (!provider.base_url.trim().is_empty()).then_some(provider.base_url.clone())
    })
}

fn spec_headers(state: &ServerState, provider_id: &str, offered_model: &str) -> Option<Value> {
    let model_key = offered_model
        .split_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or(offered_model);
    let file = state.config.providers();
    file.providers
        .get(provider_id)?
        .models
        .get(model_key)?
        .headers
        .clone()
}

/// Resolves (settings, upstream model id, realtime config) for an
/// offered voice model (`provider/modelKey`).
fn voice_offer_details(
    state: &ServerState,
    provider_id: &str,
    offered_model: &str,
) -> Option<(Value, String, Value, bool)> {
    let model_key = offered_model
        .split_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or(offered_model);
    let file = state.config.providers();
    let spec = file.providers.get(provider_id).and_then(|provider| {
        provider
            .models
            .get(model_key)
            .or_else(|| provider.models.values().find(|spec| spec.id == model_key))
    });
    match spec {
        Some(spec) => {
            let settings = spec.settings.clone().unwrap_or_else(|| json!({}));
            let realtime = settings
                .get("realtime")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let upstream_model = if spec.id.is_empty() {
                model_key.to_string()
            } else {
                spec.id.clone()
            };
            // Upstream matched offers are not "custom": only the
            // provider/model-key customs-section form triggers the
            // settings.baseURL requirement.
            let is_custom_form = offered_model
                .split_once('/')
                .is_some_and(|(prefix, _)| prefix == provider_id);
            Some((settings, upstream_model, realtime, is_custom_form))
        }
        // Builtin catalog offer (no configured spec): no settings,
        // ephemeral auth, engine defaults apply downstream.
        None => Some((json!({}), model_key.to_string(), json!({}), false)),
    }
}

/// Upstream `Realtime.connect` (`packages/ai/src/experimental/
/// realtime.ts`): brokers a session with the engine's provider.
async fn voice_connect(input: VoiceConnectInput) -> Result<Value, VoiceConnectError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|error| VoiceConnectError::Unavailable(error.to_string()))?;
    let mut session_with_model = input.session.clone();
    if let Some(object) = session_with_model.as_object_mut() {
        object.insert("model".to_string(), json!(input.upstream_model.clone()));
    }
    match input.engine.as_str() {
        "openai-live" => {
            let body = json!({"session": session_with_model, "transport": input.transport});
            let text = voice_post(
                &client,
                &format!("{}/live/sessions", input.base_url),
                input.api_key.as_deref(),
                None,
                &input.headers,
                reqwest::Body::from(serde_json::to_string(&body).unwrap_or_default()),
                "application/json",
            )
            .await?;
            let data = voice_parse_json(&text, "openai-live")?;
            let sdp = data["transport"]["sdp"]
                .as_str()
                .ok_or_else(|| {
                    VoiceConnectError::Unavailable(
                        "openai-live returned an invalid response".to_string(),
                    )
                })?
                .to_string();
            Ok(json!({"type": "webrtc", "sdp": sdp}))
        }
        "openai-realtime" => {
            if input.transport["type"] == "websocket" {
                if input.auth != "ephemeral" {
                    return voice_direct_ws(
                        "openai-realtime",
                        realtime_ws_url(&input.base_url, &input.upstream_model),
                        &input.auth,
                        input.api_key.as_deref(),
                    );
                }
                return voice_client_secret(
                    &client,
                    "openai-realtime",
                    &input.base_url,
                    &input.upstream_model,
                    input.api_key.as_deref(),
                    &input.headers,
                    json!({
                        "expires_after": {"anchor": "created_at", "seconds": 60},
                        "session": session_with_model,
                    }),
                )
                .await;
            }
            let session_json = serde_json::to_string(&session_with_model).unwrap_or_default();
            let (content_type, body) = voice_multipart_body(&input.sdp, &session_json);
            let query = match input.transport.get("dcid") {
                Some(dcid @ Value::Number(_)) => format!("?dcid={dcid}"),
                _ => String::new(),
            };
            let sdp = voice_post(
                &client,
                &format!("{}/realtime/calls{query}", input.base_url),
                input.api_key.as_deref(),
                None,
                &input.headers,
                reqwest::Body::from(body),
                &content_type,
            )
            .await?;
            Ok(json!({"type": "webrtc", "sdp": sdp}))
        }
        "xai-realtime" => {
            if input.auth != "ephemeral" {
                return voice_direct_ws(
                    "xai-realtime",
                    realtime_ws_url(&input.base_url, &input.upstream_model),
                    &input.auth,
                    input.api_key.as_deref(),
                );
            }
            voice_client_secret(
                &client,
                "xai-realtime",
                &input.base_url,
                &input.upstream_model,
                input.api_key.as_deref(),
                &input.headers,
                json!({"expires_after": {"seconds": 60}}),
            )
            .await
        }
        "gemini-live" => {
            let ws_full = voice_ws_base(&input.base_url);
            let ws_base = ws_full
                .strip_suffix("/v1beta")
                .or_else(|| ws_full.strip_suffix("/v1alpha"))
                .unwrap_or(&ws_full)
                .to_string();
            if input.auth != "ephemeral" {
                return voice_direct_ws(
                    "gemini-live",
                    format!(
                        "{ws_base}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
                    ),
                    &input.auth,
                    input.api_key.as_deref(),
                );
            }
            let now = chrono::Utc::now();
            let expires_at_ms = now.timestamp_millis() + 60_000;
            let setup = {
                let mut setup = input.session.clone();
                if let Some(object) = setup.as_object_mut() {
                    let model = format!("models/{}", input.upstream_model);
                    object.insert("model".to_string(), json!(model));
                }
                setup
            };
            let body = json!({
                "uses": 1,
                "expireTime": (now + chrono::Duration::minutes(30)).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                "newSessionExpireTime": (now + chrono::Duration::seconds(60)).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                "bidiGenerateContentSetup": setup,
            });
            let text = voice_post(
                &client,
                &format!("{}/auth_tokens", input.base_url),
                input.api_key.as_deref(),
                Some("x-goog-api-key"),
                &input.headers,
                reqwest::Body::from(serde_json::to_string(&body).unwrap_or_default()),
                "application/json",
            )
            .await?;
            let data = voice_parse_json(&text, "gemini-live")?;
            let token = data["name"].as_str().ok_or_else(|| {
                VoiceConnectError::Unavailable(
                    "gemini-live returned an invalid response".to_string(),
                )
            })?;
            Ok(json!({
                "type": "websocket",
                "url": format!("{ws_base}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContentConstrained"),
                "token": token,
                "expiresAt": expires_at_ms / 1000,
            }))
        }
        _ => Err(VoiceConnectError::Invalid(format!(
            "Unsupported voice engine: {}",
            input.engine
        ))),
    }
}

async fn voice_client_secret(
    client: &reqwest::Client,
    route: &str,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    headers: &Value,
    body: Value,
) -> Result<Value, VoiceConnectError> {
    let text = voice_post(
        client,
        &format!("{base_url}/realtime/client_secrets"),
        api_key,
        None,
        headers,
        reqwest::Body::from(serde_json::to_string(&body).unwrap_or_default()),
        "application/json",
    )
    .await?;
    let data = voice_parse_json(&text, route)?;
    let token = data["value"].as_str().ok_or_else(|| {
        VoiceConnectError::Unavailable(format!("{route} returned an invalid response"))
    })?;
    let expires_at = data["expires_at"].as_f64().ok_or_else(|| {
        VoiceConnectError::Unavailable(format!("{route} returned an invalid response"))
    })?;
    let expires_at = if expires_at.fract() == 0.0 {
        json!(expires_at as i64)
    } else {
        json!(expires_at)
    };
    Ok(json!({
        "type": "websocket",
        "url": realtime_ws_url(base_url, model),
        "token": token,
        "expiresAt": expires_at,
    }))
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

#[cfg(test)]
mod catalog_tests {
    use super::*;

    const CATALOG: &str = include_str!("catalog-fixture.json");

    #[test]
    fn parses_only_speaking_realtime_voices() {
        let catalog = parse_voice_catalog(CATALOG);
        let openai = catalog.voices.get("openai").unwrap();
        assert_eq!(openai.len(), 1, "{openai:?}");
        assert_eq!(openai[0].id, "gpt-realtime");
        assert_eq!(openai[0].api, "realtime");
        assert_eq!(openai[0].release_date, "2025-01-01");
        let google = catalog.voices.get("google").unwrap();
        assert_eq!(google[0].api, "bidi-generate-content");
        assert!(parse_voice_catalog("not json").is_empty());
    }

    #[tokio::test]
    async fn fresh_cache_skips_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir
            .path()
            .join(".deep_agents")
            .join("cache")
            .join("models-dev");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let (body_path, meta_path) = catalog_cache_files(&cache_dir, "http://127.0.0.1:1");
        std::fs::write(&body_path, CATALOG).unwrap();
        std::fs::write(
            &meta_path,
            json!({
                "updatedAt": chrono::Utc::now().timestamp_millis(),
                "version": VOICE_CATALOG_VERSION,
            })
            .to_string(),
        )
        .unwrap();
        let previous = std::env::var("STARK_MODELS_DEV_URL").ok();
        unsafe { std::env::set_var("STARK_MODELS_DEV_URL", "http://127.0.0.1:1") };
        let catalog = load_voice_catalog(dir.path()).await;
        match previous {
            Some(value) => unsafe { std::env::set_var("STARK_MODELS_DEV_URL", value) },
            None => unsafe { std::env::remove_var("STARK_MODELS_DEV_URL") },
        }
        assert_eq!(catalog.voices.get("openai").map(Vec::len), Some(1));
    }
}

#[cfg(test)]
mod form_bridge_tests {
    use super::*;

    #[tokio::test]
    async fn server_form_bridge_maps_form_service_calls_and_errors() {
        let (forms, _forms_rx) = build_form_service();
        let bridge = ServerFormBridge::new(forms.clone());
        let fields = json!([{"key": "name", "type": "string", "required": true}]);
        let created = bridge
            .create(json!({
                "id": "frm_bridge1",
                "sessionID": "ses-bridge",
                "title": "Deploy",
                "metadata": {"source": "plugin"},
                "fields": fields,
            }))
            .await
            .expect("create");
        assert_eq!(created["id"], "frm_bridge1");
        assert_eq!(created["sessionID"], "ses-bridge");
        assert_eq!(created["metadata"]["source"], "plugin");
        assert_eq!(created["fields"][0]["key"], "name");

        let listed = bridge.list(Some("ses-bridge")).await.expect("list");
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], "frm_bridge1");
        assert_eq!(bridge.list(Some("ses-other")).await.unwrap(), json!([]));
        assert_eq!(
            bridge.list(None).await.unwrap().as_array().unwrap().len(),
            1
        );

        let detail = bridge.get("frm_bridge1").await.expect("get");
        assert_eq!(detail["id"], "frm_bridge1");
        assert_eq!(detail["title"], "Deploy");
        assert_eq!(detail["state"], json!({"status": "pending"}));
        assert_eq!(
            bridge.state("frm_bridge1").await.expect("state"),
            json!({"status": "pending"})
        );

        let invalid = bridge
            .reply("frm_bridge1", json!({"nope": "x"}))
            .await
            .expect_err("invalid answer");
        assert_eq!(invalid.tag, "Form.InvalidAnswerError");
        assert_eq!(invalid.id.as_deref(), Some("frm_bridge1"));
        assert_eq!(invalid.message, "Unknown form field: nope");

        bridge
            .reply("frm_bridge1", json!({"name": "Ada"}))
            .await
            .expect("reply");
        assert_eq!(
            bridge.state("frm_bridge1").await.expect("state"),
            json!({"status": "answered", "answer": {"name": "Ada"}})
        );
        assert_eq!(
            bridge.get("frm_bridge1").await.unwrap()["state"]["status"],
            "answered"
        );

        let settled = bridge
            .reply("frm_bridge1", json!({"name": "Bo"}))
            .await
            .expect_err("already settled");
        assert_eq!(settled.tag, "Form.AlreadySettledError");
        assert_eq!(settled.id.as_deref(), Some("frm_bridge1"));

        bridge
            .create(json!({
                "id": "frm_bridge2",
                "sessionID": "ses-bridge",
                "title": "Later",
                "fields": fields,
            }))
            .await
            .expect("create second");
        bridge
            .cancel("frm_bridge2", Some("Not needed"))
            .await
            .expect("cancel");
        assert_eq!(
            bridge.state("frm_bridge2").await.unwrap(),
            json!({"status": "cancelled", "message": "Not needed"})
        );

        let duplicate = bridge
            .create(json!({
                "id": "frm_bridge2",
                "sessionID": "ses-bridge",
                "title": "Duplicate",
                "fields": fields,
            }))
            .await
            .expect_err("duplicate create");
        assert_eq!(duplicate.tag, "Form.AlreadyExistsError");
        assert_eq!(duplicate.id.as_deref(), Some("frm_bridge2"));

        let invalid_form = bridge
            .create(json!({
                "sessionID": "ses-bridge",
                "title": "Bad",
                "fields": [],
            }))
            .await
            .expect_err("invalid form");
        assert_eq!(invalid_form.tag, "Form.InvalidFormError");
        assert_eq!(invalid_form.field.as_deref(), Some("fields"));
        assert_eq!(invalid_form.message, "Form must have at least one field");

        let missing = bridge.get("frm_missing").await.expect_err("missing");
        assert_eq!(missing.tag, "Form.NotFoundError");
        assert_eq!(missing.id.as_deref(), Some("frm_missing"));
        assert_eq!(missing.message, "Form not found: frm_missing");
    }

    #[tokio::test]
    async fn server_form_bridge_ask_resolves_on_reply_and_token_cancel() {
        let (forms, _forms_rx) = build_form_service();
        let bridge = Arc::new(ServerFormBridge::new(forms.clone()));
        let fields = json!([{"key": "name", "type": "string", "required": true}]);

        let ask_bridge = bridge.clone();
        let ask_fields = fields.clone();
        let waiting = tokio::spawn(async move {
            ask_bridge
                .ask(
                    json!({
                        "id": "frm_ask1",
                        "sessionID": "ses-ask",
                        "title": "Who?",
                        "fields": ask_fields,
                    }),
                    CancellationToken::new(),
                )
                .await
        });
        wait_for_form(&forms, "frm_ask1").await;
        forms
            .reply("frm_ask1", json!({"name": "Ada"}))
            .await
            .expect("reply");
        let answered = waiting.await.unwrap().expect("ask answered");
        assert_eq!(answered["status"], "answered");
        assert_eq!(answered["answer"]["name"], "Ada");

        let token = CancellationToken::new();
        let ask_bridge = bridge.clone();
        let ask_fields = fields.clone();
        let token_for_task = token.clone();
        let waiting = tokio::spawn(async move {
            ask_bridge
                .ask(
                    json!({
                        "id": "frm_ask2",
                        "sessionID": "ses-ask",
                        "title": "Cancelled",
                        "fields": ask_fields,
                    }),
                    token_for_task,
                )
                .await
        });
        wait_for_form(&forms, "frm_ask2").await;
        token.cancel();
        let interrupted = waiting.await.unwrap().expect_err("ask interrupted");
        assert_eq!(interrupted.tag, "Form.InterruptedError");
        assert_eq!(interrupted.message, "Form ask interrupted");
        assert!(matches!(
            forms.state("frm_ask2").await.unwrap(),
            stark_core::FormState::Cancelled(None)
        ));
    }

    async fn wait_for_form(forms: &Arc<stark_core::FormService>, id: &str) {
        for _ in 0..100 {
            if forms.get(id).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("form {id} was not created");
    }

    #[tokio::test]
    async fn server_form_bridge_validates_session_existence_like_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "ws-form",
                dir.path().to_str().unwrap(),
                "Form host",
                "mock/mock",
            )
            .await
            .unwrap();
        let session_id = chat["id"].as_str().unwrap().to_string();
        let (forms, _forms_rx) = build_form_service();
        let bridge = ServerFormBridge::with_store(forms.clone(), store);
        let fields = json!([{"key": "name", "type": "string", "required": true}]);
        // Unknown session: list/create/ask refuse with upstream's tag
        // before touching the form service.
        for outcome in [
            bridge.list(Some("ses_missing")).await,
            bridge
                .create(json!({
                    "sessionID": "ses_missing",
                    "title": "Unknown",
                    "fields": fields,
                }))
                .await,
        ] {
            let error = outcome.expect_err("unknown session");
            assert_eq!(error.tag, "Session.NotFoundError");
            assert_eq!(error.id.as_deref(), Some("ses_missing"));
        }
        // A real session passes the check.
        let listed = bridge.list(Some(&session_id)).await.expect("list");
        assert_eq!(listed, json!([]));
        let created = bridge
            .create(json!({
                "id": "frm_session_ok",
                "sessionID": session_id,
                "title": "Known",
                "fields": fields,
            }))
            .await
            .expect("create on existing session");
        assert_eq!(created["sessionID"], session_id);
        // Missing sessionID on list is an invalid request, not empty.
        let invalid = bridge.list(None).await.expect_err("missing sessionID");
        assert_eq!(invalid.tag, "InvalidRequestError");
    }
}
