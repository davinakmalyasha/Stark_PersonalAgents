//! Canonical permission service — port of upstream
//! `packages/core/src/permission.ts` + `permission/policy.ts` +
//! `permission/saved.ts` evaluation semantics.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/permission.ts):
//! managed-policy statements and the plugin `permission.evaluate`
//! hook are not consulted (no Stark equivalents); agent rules come
//! from Stark's scope-keyed permissions.json (via the injected
//! resolver) instead of agent-definition rulesets, and the
//! no-rule-match default is Stark's `default_effect` (external
//! directory / doom loop / env-file reads ask, everything else
//! allows) instead of upstream's permissive builtin agent tables.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use stark_contract::ServerEvent;
use stark_store::ChatStore;
use stark_tools::{PermissionAskError, PermissionAskInput, PermissionAskResult, PermissionAsker};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: String,
}

impl From<stark_policy::PermissionRule> for PermissionRule {
    fn from(rule: stark_policy::PermissionRule) -> Self {
        Self {
            action: rule.action,
            resource: rule.resource,
            effect: rule.effect.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PermissionRequest {
    pub id: String,
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub save: Option<Vec<String>>,
    pub metadata: Option<Value>,
    pub source: Option<Value>,
    pub message: Option<String>,
}

impl PermissionRequest {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "sessionID": self.session_id,
            "action": self.action,
            "resources": self.resources,
        });
        if let Some(save) = &self.save {
            value["save"] = json!(save);
        }
        if let Some(metadata) = &self.metadata {
            value["metadata"] = json!(metadata);
        }
        if let Some(source) = &self.source {
            value["source"] = json!(source);
        }
        if let Some(message) = &self.message {
            value["message"] = json!(message);
        }
        value
    }
}

type AgentRulesResolver = Arc<dyn Fn(&str) -> Vec<stark_policy::PermissionRule> + Send + Sync>;
type EmitFn = Arc<dyn Fn(ServerEvent) + Send + Sync>;

struct Pending {
    request: PermissionRequest,
    input: PermissionAskInput,
    tx: oneshot::Sender<Result<(), PermissionAskError>>,
}

pub struct PermissionService {
    store: ChatStore,
    agent_rules: AgentRulesResolver,
    emit: EmitFn,
    pending: Mutex<Vec<(String, Pending)>>,
    /// Nested call id → root parent call id (upstream
    /// `Permission.nested`): requests from nested/CodeMode calls
    /// show on the parent call's row.
    parents: Mutex<std::collections::HashMap<String, String>>,
    closed: AtomicBool,
}

// ---------------------------------------------------------------------------
// Policy evaluation (upstream permission/policy.ts)

const PATH_ACTIONS: [&str; 3] = ["external_directory", "read", "edit"];
const EXPLICIT_ACTIONS: [&str; 1] = ["artifact_publish"];

fn matches_action(rule: &PermissionRule, action: &str) -> bool {
    if rule.effect == "allow" && rule.action != action && EXPLICIT_ACTIONS.contains(&action) {
        return false;
    }
    // Action matching uses the plain wildcard default (win32 only),
    // not the path-aware ignores_case rules.
    wildcard_match(action, &rule.action, cfg!(windows))
}

fn match_last<'a>(
    rules: &'a [PermissionRule],
    action: &str,
    resource: &str,
) -> Option<&'a PermissionRule> {
    let ignore = ignores_case(action, Some(resource));
    rules.iter().rev().find(|rule| {
        matches_action(rule, action) && wildcard_match(resource, &rule.resource, ignore)
    })
}

fn wildcard_match(input: &str, pattern: &str, ignore_case: bool) -> bool {
    let normalized = input.replace('\\', "/");
    let pat = pattern.replace('\\', "/");
    // Upstream compiles a trailing " .*" to an optional suffix.
    let candidates: Vec<String> = match pat.strip_suffix(" .*") {
        Some(stripped) => vec![pat.clone(), stripped.to_string()],
        None => vec![pat],
    };
    candidates
        .iter()
        .any(|candidate| glob_match(&normalized, candidate, ignore_case))
}

fn glob_match(input: &str, pattern: &str, ignore_case: bool) -> bool {
    let (input, pattern) = if ignore_case {
        (input.to_lowercase(), pattern.to_lowercase())
    } else {
        (input.to_string(), pattern.to_string())
    };
    let input: Vec<char> = input.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    // Classic glob DP: `*` any run (incl. separators), `?` one char.
    let mut prev = vec![false; input.len() + 1];
    prev[0] = true;
    for &pc in &pattern {
        let mut cur = vec![false; input.len() + 1];
        match pc {
            '*' => {
                let mut reachable = prev[0];
                cur[0] = reachable;
                for j in 1..=input.len() {
                    reachable = reachable || prev[j];
                    cur[j] = reachable;
                }
            }
            '?' => {
                cur[1..].copy_from_slice(&prev[..input.len()]);
            }
            literal => {
                for j in 1..=input.len() {
                    cur[j] = prev[j - 1] && input[j - 1] == literal;
                }
            }
        }
        prev = cur;
    }
    prev[input.len()]
}

fn windows_rest(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || value.starts_with("//")
        || value.starts_with("\\\\")
}

fn machine_rest(rest: &str) -> bool {
    (rest.starts_with('/') && !rest.starts_with("//"))
        || rest.starts_with('~')
        || windows_rest(rest)
        || rest.starts_with('\\')
        || rest == "*"
}

fn is_machine_name(prefix: &str) -> bool {
    // Upstream Machine.Name: ^[a-z][a-z0-9-]{1,62}$ excluding "local".
    let mut chars = prefix.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    (2..=63).contains(&prefix.len())
        && prefix != "local"
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_workspace_id(prefix: &str) -> bool {
    prefix.len() > 4
        && prefix.starts_with("wrk_")
        && prefix[4..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn platform_case_insensitive() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// Upstream `ignoresCase` (location/machine options collapsed: Stark
/// server locations are local, so the machine/workspace branches
/// fold to the workspace prefix check + platform default).
fn ignores_case(action: &str, resource: Option<&str>) -> bool {
    if !PATH_ACTIONS.contains(&action) {
        return cfg!(windows);
    }
    if let Some(resource) = resource {
        if windows_rest(resource) {
            return true;
        }
        if let Some(colon) = resource.find(':')
            && colon > 1
        {
            let prefix = &resource[..colon];
            let rest = &resource[colon + 1..];
            let is_workspace = is_workspace_id(prefix);
            if (prefix == "local" || is_machine_name(prefix) || is_workspace) && windows_rest(rest)
            {
                return true;
            }
            if is_workspace {
                return false;
            }
            if is_machine_name(prefix) && machine_rest(rest) {
                return platform_case_insensitive();
            }
        }
    }
    platform_case_insensitive()
}

fn default_effect_for(action: &str, resource: &str) -> &'static str {
    stark_policy::default_effect(action, resource).as_str()
}

/// One resource under base+saved fallback layers. Returns
/// (effect, matched_any_layer).
fn evaluate_one(
    action: &str,
    resource: &str,
    base: &[PermissionRule],
    saved: &[PermissionRule],
) -> (String, bool) {
    let base_match = match_last(base, action, resource);
    if let Some(rule) = base_match
        && rule.effect != "ask"
    {
        return (rule.effect.clone(), true);
    }
    if let Some(rule) = match_last(saved, action, resource) {
        return (rule.effect.clone(), true);
    }
    match base_match {
        Some(rule) => (rule.effect.clone(), true),
        None => {
            // Explicit actions (artifact_publish) are never granted
            // by the default layer: unmatched means ask, exactly as
            // upstream's synthetic default rule.
            if EXPLICIT_ACTIONS.contains(&action) {
                ("ask".to_string(), false)
            } else {
                (default_effect_for(action, resource).to_string(), false)
            }
        }
    }
}

fn evaluate_with_override(
    action: &str,
    resource: &str,
    base: &[PermissionRule],
    saved: &[PermissionRule],
    override_rules: &[PermissionRule],
) -> String {
    if let Some(rule) = match_last(override_rules, action, resource) {
        return rule.effect.clone();
    }
    evaluate_one(action, resource, base, saved).0
}

fn is_universal_pattern(pattern: &str) -> bool {
    // Upstream: one or more `*`, optionally followed by trailing ` *`.
    let core = pattern.strip_suffix(" *").unwrap_or(pattern);
    !core.is_empty() && core.chars().all(|c| c == '*')
}

fn reachable_effects(rules: &[PermissionRule], action: &str) -> std::collections::HashSet<String> {
    let mut reachable: std::collections::HashSet<String> =
        ["ask".to_string()].into_iter().collect();
    for rule in rules.iter().filter(|rule| matches_action(rule, action)) {
        if is_universal_pattern(&rule.resource) {
            reachable = [rule.effect.clone()].into_iter().collect();
        } else {
            reachable.insert(rule.effect.clone());
        }
    }
    reachable
}

/// Upstream `relevant()` for the fallback composition used here:
/// saved (secondary) rules first when the base can still ask.
fn relevant_rules(
    base: &[PermissionRule],
    saved: &[PermissionRule],
    action: &str,
) -> Vec<PermissionRule> {
    let base_relevant: Vec<PermissionRule> = base
        .iter()
        .filter(|rule| matches_action(rule, action))
        .cloned()
        .collect();
    if !reachable_effects(base, action).contains("ask") {
        return base_relevant;
    }
    let mut out: Vec<PermissionRule> = saved
        .iter()
        .filter(|rule| matches_action(rule, action))
        .cloned()
        .collect();
    out.extend(base_relevant);
    out
}

fn combine_effects(effects: &[String]) -> String {
    if effects.iter().any(|effect| effect == "deny") {
        "deny".to_string()
    } else if effects.iter().any(|effect| effect == "ask") {
        "ask".to_string()
    } else {
        "allow".to_string()
    }
}

// ---------------------------------------------------------------------------
// Service

struct Evaluation {
    effect: String,
    message: Option<String>,
    save: Option<Vec<String>>,
    rules: Vec<PermissionRule>,
}

fn blocked_error(input: &PermissionAskInput, evaluation: &Evaluation) -> PermissionAskError {
    PermissionAskError::Blocked {
        message: evaluation
            .message
            .clone()
            .unwrap_or_else(|| format!("Permission denied: {}", input.action)),
        rules: evaluation
            .rules
            .iter()
            .cloned()
            .map(|rule| stark_policy::PermissionRule {
                action: rule.action,
                resource: rule.resource,
                effect: stark_policy::Effect::parse(&rule.effect)
                    .unwrap_or(stark_policy::Effect::Deny),
            })
            .collect(),
        permission: input.action.clone(),
        resources: input.resources.clone(),
    }
}

fn source_message_id(source: &Option<Value>) -> Option<String> {
    source
        .as_ref()
        .and_then(|value| value.get("messageID"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

impl PermissionService {
    pub fn new(store: ChatStore, agent_rules: AgentRulesResolver, emit: EmitFn) -> Arc<Self> {
        Arc::new(Self {
            store,
            agent_rules,
            emit,
            pending: Mutex::new(Vec::new()),
            parents: Mutex::new(std::collections::HashMap::new()),
            closed: AtomicBool::new(false),
        })
    }

    fn session_rules(row: &Value) -> Vec<PermissionRule> {
        row.get("permissions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(PermissionRule {
                            action: item.get("action")?.as_str()?.to_ascii_lowercase(),
                            resource: item
                                .get("resource")
                                .and_then(Value::as_str)
                                .unwrap_or("*")
                                .to_string(),
                            effect: item.get("effect")?.as_str()?.to_string(),
                        })
                    })
                    .filter(|rule| matches!(rule.effect.as_str(), "allow" | "deny" | "ask"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Loads (base rules, saved rules, project id) for a session:
    /// agent rules (injected resolver) overridden by session rules,
    /// plus per-project saved allows.
    async fn configured_layers(
        &self,
        session_id: &str,
        agent: Option<&str>,
    ) -> Result<(Vec<PermissionRule>, Vec<PermissionRule>, String), PermissionAskError> {
        let row = match self.store.get_chat(session_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return Err(PermissionAskError::SessionNotFound),
            Err(error) => return Err(PermissionAskError::Internal(error.to_string())),
        };
        let project_id = row
            .get("workspaceId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let agent_key = agent
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                row.get("agentKey")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "agent".to_string());
        let mut base: Vec<PermissionRule> = (self.agent_rules)(&agent_key)
            .into_iter()
            .map(PermissionRule::from)
            .collect();
        base.extend(Self::session_rules(&row));
        let saved: Vec<PermissionRule> =
            match self.store.permission_saved_list(Some(&project_id)).await {
                Ok(rows) => rows
                    .into_iter()
                    .map(|saved| PermissionRule {
                        action: saved.action.to_ascii_lowercase(),
                        resource: saved.resource,
                        effect: "allow".to_string(),
                    })
                    .collect(),
                Err(error) => return Err(PermissionAskError::Internal(error.to_string())),
            };
        Ok((base, saved, project_id))
    }

    async fn evaluate_input(
        &self,
        input: &PermissionAskInput,
    ) -> Result<Evaluation, PermissionAskError> {
        // Actions evaluate lowercase (Stark gate/file rules are
        // lowercase-canonical); the request keeps the original.
        let action = input.action.to_ascii_lowercase();
        let (base, saved, _project_id) = self
            .configured_layers(&input.session_id, input.agent.as_deref())
            .await?;

        let base_effects: Vec<String> = input
            .resources
            .iter()
            .map(|resource| {
                match_last(&base, &action, resource)
                    .map(|rule| rule.effect.clone())
                    .unwrap_or_else(|| default_effect_for(&action, resource).to_string())
            })
            .collect();
        if combine_effects(&base_effects) == "deny" {
            return Ok(Evaluation {
                effect: "deny".to_string(),
                message: None,
                save: input.save.clone(),
                rules: relevant_rules(&base, &[], &action),
            });
        }

        let effects: Vec<String> = input
            .resources
            .iter()
            .map(|resource| evaluate_one(&action, resource, &base, &saved).0)
            .collect();
        let effect = combine_effects(&effects);

        if effect == "ask"
            && let Some(unattended) = &input.unattended
        {
            let unattended_rules: Vec<PermissionRule> = unattended
                .iter()
                .cloned()
                .map(PermissionRule::from)
                .collect();
            let settled: Vec<String> = input
                .resources
                .iter()
                .map(|resource| {
                    evaluate_with_override(&action, resource, &base, &saved, &unattended_rules)
                })
                .collect();
            if combine_effects(&settled) == "allow" {
                return Ok(Evaluation {
                    effect: "allow".to_string(),
                    message: None,
                    save: input.save.clone(),
                    rules: relevant_rules(&base, &saved, &action),
                });
            }
            return Ok(Evaluation {
                effect: "deny".to_string(),
                message: Some(format!(
                    "Permission {} needs approval, and nobody is present to give it",
                    input.action
                )),
                save: input.save.clone(),
                rules: relevant_rules(&base, &saved, &action),
            });
        }

        Ok(Evaluation {
            effect,
            message: None,
            save: input.save.clone(),
            rules: relevant_rules(&base, &saved, &action),
        })
    }

    fn build_request(
        &self,
        input: &PermissionAskInput,
        evaluation: &Evaluation,
    ) -> PermissionRequest {
        PermissionRequest {
            id: input
                .id
                .clone()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(stark_store::new_permission_id),
            session_id: input.session_id.clone(),
            action: input.action.clone(),
            resources: input.resources.clone(),
            save: evaluation.save.clone(),
            metadata: input.metadata.clone(),
            source: input.source.clone(),
            message: evaluation.message.clone(),
        }
    }

    /// Registers `call` as nested inside `parent` (upstream
    /// `Permission.nested` acquire half; flattening to the root).
    pub async fn nested_register(&self, call: &str, parent: &str) {
        let root = self
            .parents
            .lock()
            .await
            .get(parent)
            .cloned()
            .unwrap_or_else(|| parent.to_string());
        self.parents.lock().await.insert(call.to_string(), root);
    }

    pub async fn nested_release(&self, call: &str) {
        self.parents.lock().await.remove(call);
    }

    async fn row_mapped_source(&self, source: Option<Value>) -> Option<Value> {
        let source = source?;
        let id = source.get("id")?.as_str()?;
        let parent = self.parents.lock().await.get(id).cloned()?;
        let mut mapped = source;
        if let Some(object) = mapped.as_object_mut() {
            object.insert("id".to_string(), json!(parent));
        }
        Some(mapped)
    }

    async fn create_pending(
        &self,
        mut request: PermissionRequest,
        input: PermissionAskInput,
    ) -> Result<oneshot::Receiver<Result<(), PermissionAskError>>, PermissionAskError> {
        request.source = self.row_mapped_source(request.source.clone()).await;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if pending.iter().any(|(id, _)| *id == request.id) {
                return Err(PermissionAskError::AlreadyExists(request.id.clone()));
            }
            if self.closed.load(Ordering::SeqCst) {
                let _ = tx.send(Err(PermissionAskError::Cancelled));
                return Ok(rx);
            }
            pending.push((
                request.id.clone(),
                Pending {
                    request: request.clone(),
                    input,
                    tx,
                },
            ));
        }
        (self.emit)(ServerEvent::new("permission.asked", request.to_json()));
        Ok(rx)
    }

    async fn remove_pending(&self, id: &str) {
        self.pending
            .lock()
            .await
            .retain(|(pending_id, _)| pending_id != id);
    }

    pub async fn ask(
        &self,
        input: PermissionAskInput,
    ) -> Result<PermissionAskResult, PermissionAskError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(PermissionAskResult {
                id: input
                    .id
                    .clone()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(stark_store::new_permission_id),
                effect: "deny".to_string(),
            });
        }
        let evaluation = self.evaluate_input(&input).await?;
        let request = self.build_request(&input, &evaluation);
        let id = request.id.clone();
        let effect = evaluation.effect.clone();
        if effect == "ask" {
            self.create_pending(request, input).await?;
        }
        Ok(PermissionAskResult { id, effect })
    }

    pub async fn assert(
        &self,
        input: PermissionAskInput,
        cancel: CancellationToken,
    ) -> Result<(), PermissionAskError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PermissionAskError::Cancelled);
        }
        let evaluation = self.evaluate_input(&input).await?;
        match evaluation.effect.as_str() {
            "allow" => Ok(()),
            "deny" => Err(blocked_error(&input, &evaluation)),
            _ => {
                let request = self.build_request(&input, &evaluation);
                let id = request.id.clone();
                let mut rx = self.create_pending(request, input).await?;
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        self.remove_pending(&id).await;
                        return Err(PermissionAskError::Declined);
                    }
                    result = &mut rx => result.unwrap_or(Err(PermissionAskError::Declined)),
                };
                self.remove_pending(&id).await;
                outcome
            }
        }
    }

    pub async fn assert_not_denied(
        &self,
        input: PermissionAskInput,
    ) -> Result<(), PermissionAskError> {
        let evaluation = self.evaluate_input(&input).await?;
        if evaluation.effect == "deny" {
            return Err(blocked_error(&input, &evaluation));
        }
        Ok(())
    }

    /// Upstream `isActionDenied` over the configured policy with
    /// saved fallback: true only when every resource is guaranteed
    /// deny.
    pub async fn is_action_denied(
        &self,
        session_id: &str,
        agent: Option<String>,
        action: &str,
    ) -> Result<bool, PermissionAskError> {
        let action = action.to_ascii_lowercase();
        let (base, saved, _project_id) =
            self.configured_layers(session_id, agent.as_deref()).await?;
        let base_reachable = reachable_effects(&base, &action);
        let reachable = if base_reachable.contains("ask") {
            let mut merged: std::collections::HashSet<String> = base_reachable
                .into_iter()
                .filter(|effect| effect != "ask")
                .collect();
            merged.extend(reachable_effects(&saved, &action));
            merged
        } else {
            base_reachable
        };
        Ok(reachable.len() == 1 && reachable.contains("deny"))
    }

    pub async fn reply(
        &self,
        request_id: &str,
        reply: &str,
        message: Option<&str>,
    ) -> Result<(), PermissionAskError> {
        let item = {
            let mut pending = self.pending.lock().await;
            let Some(position) = pending.iter().position(|(id, _)| id == request_id) else {
                return Err(PermissionAskError::NotFound);
            };
            pending.remove(position).1
        };
        let request = item.request.clone();
        (self.emit)(ServerEvent::new(
            "permission.replied",
            json!({
                "sessionID": request.session_id,
                "requestID": request_id,
                "reply": reply,
            }),
        ));
        if reply == "reject" {
            let outcome = match message {
                Some(feedback) => Err(PermissionAskError::Corrected(feedback.to_string())),
                None => Err(PermissionAskError::Declined),
            };
            let _ = item.tx.send(outcome.clone());
            // Cascade: same session + same source message batch.
            let batch: Vec<(String, Pending)> = {
                let mut pending = self.pending.lock().await;
                let mut taken = Vec::new();
                let mut rest = Vec::new();
                for pair in pending.drain(..) {
                    if pair.1.request.session_id == request.session_id
                        && source_message_id(&pair.1.request.source)
                            == source_message_id(&request.source)
                    {
                        taken.push(pair);
                    } else {
                        rest.push(pair);
                    }
                }
                *pending = rest;
                taken
            };
            for (id, other) in batch {
                (self.emit)(ServerEvent::new(
                    "permission.replied",
                    json!({
                        "sessionID": other.request.session_id,
                        "requestID": id,
                        "reply": "reject",
                    }),
                ));
                let _ = other.tx.send(outcome.clone());
            }
            return Ok(());
        }
        let mut save_error: Option<String> = None;
        if reply == "always"
            && let Some(save) = &request.save
            && !save.is_empty()
        {
            match self.store.get_chat(&request.session_id).await {
                Ok(Some(row)) => {
                    let project_id = row
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Err(error) = self
                        .store
                        .permission_saved_add(&project_id, &request.action, save)
                        .await
                    {
                        save_error = Some(error.to_string());
                    }
                }
                Ok(None) => save_error = Some("session not found".to_string()),
                Err(error) => save_error = Some(error.to_string()),
            }
        }
        let _ = item.tx.send(Ok(()));
        if let Some(message) = save_error {
            // The waiter was already released (upstream dies here);
            // surface the persistence failure to the reply caller
            // and skip the cascade (nothing new was saved).
            tracing::error!(
                "permission always-save failed for {}: {message}",
                request.id
            );
            return Err(PermissionAskError::Internal(message));
        }
        if reply != "always" || request.save.as_ref().is_none_or(|save| save.is_empty()) {
            return Ok(());
        }
        // Cascade: other pending requests settled by the new saved rule.
        let candidates: Vec<(String, PermissionAskInput)> = {
            let pending = self.pending.lock().await;
            pending
                .iter()
                .filter(|(_, item)| {
                    item.request
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get("required"))
                        .and_then(Value::as_bool)
                        != Some(true)
                })
                .map(|(id, item)| (id.clone(), item.input.clone()))
                .collect()
        };
        for (id, input) in candidates {
            if !matches!(self.evaluate_input(&input).await, Ok(evaluation) if evaluation.effect == "allow")
            {
                continue;
            }
            let taken = {
                let mut pending = self.pending.lock().await;
                pending
                    .iter()
                    .position(|(pending_id, _)| pending_id == &id)
                    .map(|position| pending.remove(position).1)
            };
            if let Some(other) = taken {
                (self.emit)(ServerEvent::new(
                    "permission.replied",
                    json!({
                        "sessionID": other.request.session_id,
                        "requestID": id,
                        "reply": "always",
                    }),
                ));
                let _ = other.tx.send(Ok(()));
            }
        }
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Option<PermissionRequest> {
        self.pending
            .lock()
            .await
            .iter()
            .find(|(pending_id, _)| pending_id == id)
            .map(|(_, item)| item.request.clone())
    }

    pub async fn list(&self) -> Vec<PermissionRequest> {
        self.pending
            .lock()
            .await
            .iter()
            .map(|(_, item)| item.request.clone())
            .collect()
    }

    pub async fn for_session(&self, session_id: &str) -> Vec<PermissionRequest> {
        self.pending
            .lock()
            .await
            .iter()
            .filter(|(_, item)| item.request.session_id == session_id)
            .map(|(_, item)| item.request.clone())
            .collect()
    }

    async fn drain_pending(&self) -> Vec<(String, Pending)> {
        let drained = {
            let mut pending = self.pending.lock().await;
            std::mem::take(&mut *pending)
        };
        self.parents.lock().await.clear();
        drained
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (id, item) in self.drain_pending().await {
            (self.emit)(ServerEvent::new(
                "permission.replied",
                json!({
                    "sessionID": item.request.session_id,
                    "requestID": id,
                    "reply": "reject",
                }),
            ));
            let _ = item.tx.send(Err(PermissionAskError::Cancelled));
        }
    }

    /// Cancels every pending request for a location reload without
    /// closing the service, matching upstream `LocationLifecycle.shutdown`
    /// (`permission.close` on a rebuilt Location).
    pub async fn cancel_pending(&self) {
        for (id, item) in self.drain_pending().await {
            (self.emit)(ServerEvent::new(
                "permission.replied",
                json!({
                    "sessionID": item.request.session_id,
                    "requestID": id,
                    "reply": "reject",
                }),
            ));
            let _ = item.tx.send(Err(PermissionAskError::Cancelled));
        }
    }

    /// Settles every pending request of a deleted session as rejected
    /// (upstream interaction settlement on `session.deleted`).
    pub async fn reject_session(&self, session_id: &str) {
        let drained: Vec<(String, Pending)> = {
            let mut pending = self.pending.lock().await;
            let mut taken = Vec::new();
            let mut rest = Vec::new();
            for pair in pending.drain(..) {
                if pair.1.request.session_id == session_id {
                    taken.push(pair);
                } else {
                    rest.push(pair);
                }
            }
            *pending = rest;
            taken
        };
        for (id, item) in drained {
            (self.emit)(ServerEvent::new(
                "permission.replied",
                json!({
                    "sessionID": session_id,
                    "requestID": id,
                    "reply": "reject",
                }),
            ));
            let _ = item.tx.send(Err(PermissionAskError::Declined));
        }
    }
}

impl PermissionAsker for PermissionService {
    fn assert_permission<'a>(
        &'a self,
        input: PermissionAskInput,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>>
    {
        Box::pin(self.assert(input, cancel))
    }

    fn assert_not_denied<'a>(
        &'a self,
        input: PermissionAskInput,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>>
    {
        Box::pin(self.assert_not_denied(input))
    }

    fn is_action_denied<'a>(
        &'a self,
        session_id: &'a str,
        agent: Option<String>,
        action: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<bool, PermissionAskError>> + Send + 'a>>
    {
        Box::pin(self.is_action_denied(session_id, agent, action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stark_store::ChatStore;

    async fn service_with_session() -> (tempfile::TempDir, Arc<PermissionService>, ChatStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat("ses-perm", "ws-1", "/tmp", "", "t")
            .await
            .unwrap();
        let service =
            PermissionService::new(store.clone(), Arc::new(|_| Vec::new()), Arc::new(|_| {}));
        (dir, service, store)
    }

    fn input(action: &str, resources: &[&str]) -> PermissionAskInput {
        PermissionAskInput {
            id: None,
            session_id: "ses-perm".to_string(),
            agent: None,
            action: action.to_string(),
            resources: resources.iter().map(|r| r.to_string()).collect(),
            save: None,
            metadata: None,
            source: None,
            unattended: None,
        }
    }

    #[tokio::test]
    async fn session_rules_and_saved_fallback() {
        let (_dir, service, store) = service_with_session().await;
        // Default: bash allows (Stark default), external_directory asks.
        assert_eq!(
            service.ask(input("bash", &["ls"])).await.unwrap().effect,
            "allow"
        );
        let asked = service
            .ask(input("external_directory", &["/x"]))
            .await
            .unwrap();
        assert_eq!(asked.effect, "ask");
        assert_eq!(service.list().await.len(), 1);
        service.reply(&asked.id, "once", None).await.unwrap();
        assert!(service.list().await.is_empty());

        // Session deny wins over the default.
        store
            .set_chat_permissions(
                "ses-perm",
                &json!([{"action": "bash", "resource": "*", "effect": "deny"}]),
            )
            .await
            .unwrap();
        let denied = service.ask(input("bash", &["ls"])).await.unwrap();
        assert_eq!(denied.effect, "deny");

        // Saved fallback settles asks after rules are cleared.
        store
            .set_chat_permissions("ses-perm", &json!([]))
            .await
            .unwrap();
        store
            .permission_saved_add("ws-1", "external_directory", &["/x".to_string()])
            .await
            .unwrap();
        let saved = service
            .ask(input("external_directory", &["/x"]))
            .await
            .unwrap();
        assert_eq!(saved.effect, "allow");
        assert!(service.list().await.is_empty());
    }

    #[tokio::test]
    async fn reject_cascades_by_source_message() {
        let (_dir, service, _store) = service_with_session().await;
        let mut handles = Vec::new();
        for (id, call) in [("per_a", "call_a"), ("per_b", "call_b")] {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                service
                    .assert(
                        PermissionAskInput {
                            id: Some(id.to_string()),
                            source: Some(json!({
                                "type": "tool",
                                "messageID": "msg_1",
                                "id": call,
                            })),
                            ..input("external_directory", &["/x"])
                        },
                        CancellationToken::new(),
                    )
                    .await
            }));
        }
        for _ in 0..50 {
            if service.list().await.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(service.list().await.len(), 2);
        service
            .reply("per_a", "reject", Some("nope"))
            .await
            .unwrap();
        for handle in handles {
            let outcome = handle.await.unwrap();
            assert!(
                matches!(outcome, Err(PermissionAskError::Corrected(ref feedback)) if feedback == "nope"),
                "{outcome:?}"
            );
        }
        assert!(service.list().await.is_empty());
    }

    #[tokio::test]
    async fn cancel_pending_settles_with_cancelled_and_keeps_service_open() {
        let (_dir, service, _store) = service_with_session().await;
        let handle = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .assert(
                        input("external_directory", &["/x"]),
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if service.list().await.len() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(service.list().await.len(), 1);
        service.cancel_pending().await;
        let outcome = handle.await.unwrap();
        assert!(
            matches!(outcome, Err(PermissionAskError::Cancelled)),
            "{outcome:?}"
        );
        assert!(service.list().await.is_empty());
        // A reload rebuilds services without permanently closing them.
        let again = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .assert(
                        input("external_directory", &["/y"]),
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if service.list().await.len() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let request = service.list().await;
        assert_eq!(request.len(), 1);
        service.reply(&request[0].id, "once", None).await.unwrap();
        assert!(again.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn unattended_rules_settle_asks() {
        let (_dir, service, _store) = service_with_session().await;
        let deny_all = PermissionAskInput {
            unattended: Some(vec![stark_policy::PermissionRule {
                action: "*".to_string(),
                resource: "*".to_string(),
                effect: stark_policy::Effect::Deny,
            }]),
            ..input("external_directory", &["/x"])
        };
        let blocked = service
            .assert(deny_all, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(&blocked, PermissionAskError::Blocked { message, .. } if message.contains("nobody is present")),
            "{blocked:?}"
        );
        let allow = PermissionAskInput {
            unattended: Some(vec![stark_policy::PermissionRule {
                action: "external_directory".to_string(),
                resource: "*".to_string(),
                effect: stark_policy::Effect::Allow,
            }]),
            ..input("external_directory", &["/x"])
        };
        service
            .assert(allow, CancellationToken::new())
            .await
            .unwrap();
        assert!(service.list().await.is_empty());
    }

    #[tokio::test]
    async fn gate_delegates_to_service() {
        let (dir, service, store) = service_with_session().await;
        let mut ctx = stark_tools::ToolContext::new(
            dir.path(),
            "ses-perm",
            Arc::new(stark_tools::QuestionBroker::new()),
        )
        .with_harness_root(dir.path())
        .with_permission_asker(Some(service.clone()));
        ctx.scope = "developer".to_string();

        // Session deny blocks through the canonical gate.
        store
            .set_chat_permissions(
                "ses-perm",
                &json!([{"action": "bash", "resource": "*", "effect": "deny"}]),
            )
            .await
            .unwrap();
        let blocked = stark_tools::gate(&ctx, "bash", &["ls".to_string()], "bash ls").await;
        let blocked = blocked.expect("deny blocks");
        assert!(
            blocked.content.contains("Permission denied: bash"),
            "{}",
            blocked.content
        );

        // Ask path: gate pends, a reply settles it.
        store
            .set_chat_permissions("ses-perm", &json!([]))
            .await
            .unwrap();
        let gate_ctx = ctx.clone();
        let task = tokio::spawn(async move {
            stark_tools::gate(&gate_ctx, "external_directory", &["/x".to_string()], "/x").await
        });
        let mut request_id = String::new();
        for _ in 0..50 {
            if let Some(request) = service.list().await.into_iter().next() {
                request_id = request.id;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!request_id.is_empty());
        service.reply(&request_id, "once", None).await.unwrap();
        assert!(task.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn assert_waits_for_reply_and_always_saves() {
        let (_dir, service, store) = service_with_session().await;
        let task = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .assert(
                        PermissionAskInput {
                            save: Some(vec!["/x".to_string()]),
                            ..input("external_directory", &["/x"])
                        },
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        // Wait for the pending request to appear.
        let mut request_id = String::new();
        for _ in 0..50 {
            if let Some(request) = service.list().await.into_iter().next() {
                request_id = request.id;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!request_id.is_empty());
        service.reply(&request_id, "always", None).await.unwrap();
        task.await.unwrap().unwrap();
        let saved = store.permission_saved_list(Some("ws-1")).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].resource, "/x");
    }
}
