//! Form service — port of upstream `packages/core/src/form.ts`
//! (create/ask/get/list/state/reply/cancel/close, validation,
//! 10-minute settled retention, session-delete settlement).
//! The canonical HTTP surface is only `GET /api/form`; create/ask
//! are producer APIs (plugin host, MCP elicitation) in upstream.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use stark_contract::ServerEvent;
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

const RETENTION: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub enum FormState {
    Pending,
    Answered(Value),
    Cancelled(Option<String>),
}

impl FormState {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Pending => json!({"status": "pending"}),
            Self::Answered(answer) => json!({"status": "answered", "answer": answer}),
            Self::Cancelled(message) => {
                let mut value = json!({"status": "cancelled"});
                if let Some(message) = message {
                    value["message"] = json!(message);
                }
                value
            }
        }
    }

    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
}

#[derive(Debug, Clone)]
pub struct FormInfo {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub metadata: Option<Value>,
    pub fields: Vec<Value>,
}

impl FormInfo {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "sessionID": self.session_id,
            "title": self.title,
            "fields": self.fields,
        });
        if let Some(metadata) = &self.metadata {
            value["metadata"] = json!(metadata);
        }
        value
    }
}

#[derive(Debug, Clone)]
pub struct FormCreateInput {
    pub id: Option<String>,
    pub session_id: String,
    pub title: String,
    pub metadata: Option<Value>,
    pub fields: Vec<Value>,
}

#[derive(Debug, Clone)]
pub enum FormError {
    NotFound(String),
    AlreadySettled(String),
    AlreadyExists(String),
    InvalidAnswer { id: String, message: String },
    InvalidForm(String),
    Interrupted,
}

impl std::fmt::Display for FormError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "Form not found: {id}"),
            Self::AlreadySettled(id) => write!(f, "Form already settled: {id}"),
            Self::AlreadyExists(id) => write!(f, "Form already exists: {id}"),
            Self::InvalidAnswer { message, .. } => write!(f, "{message}"),
            Self::InvalidForm(message) => write!(f, "{message}"),
            Self::Interrupted => write!(f, "Form ask interrupted"),
        }
    }
}

impl std::error::Error for FormError {}

type EmitFn = Arc<dyn Fn(ServerEvent) + Send + Sync>;

struct Entry {
    form: FormInfo,
    state: FormState,
    settled_at: Option<Instant>,
    tx: Option<oneshot::Sender<FormState>>,
    seq: u64,
}

pub struct FormService {
    emit: EmitFn,
    entries: Mutex<HashMap<String, Entry>>,
    next_seq: std::sync::atomic::AtomicU64,
    closed: AtomicBool,
}

/// Cancels the form on drop unless settled (upstream
/// `onInterrupt(cancel)` for the `ask` fiber).
struct AskCancelGuard {
    service: Arc<FormService>,
    id: String,
    settled: bool,
}

impl Drop for AskCancelGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let service = self.service.clone();
        let id = self.id.clone();
        tokio::spawn(async move {
            let _ = service.cancel(&id, None).await;
        });
    }
}

pub fn new_form_id() -> String {
    format!("frm_{}", &uuid::Uuid::new_v4().simple().to_string()[..26])
}

impl FormService {
    pub fn new(emit: EmitFn) -> Arc<Self> {
        Arc::new(Self {
            emit,
            entries: Mutex::new(HashMap::new()),
            next_seq: std::sync::atomic::AtomicU64::new(0),
            closed: AtomicBool::new(false),
        })
    }

    fn evict_expired(entries: &mut HashMap<String, Entry>) {
        let now = Instant::now();
        entries.retain(|_, entry| {
            entry.state.is_pending()
                || entry
                    .settled_at
                    .is_some_and(|settled| now.duration_since(settled) < RETENTION)
        });
    }

    async fn create_entry(
        &self,
        input: FormCreateInput,
    ) -> Result<(FormInfo, oneshot::Receiver<FormState>), FormError> {
        let id = input
            .id
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(new_form_id);
        let (tx, rx) = oneshot::channel();
        let form = {
            let mut entries = self.entries.lock().await;
            Self::evict_expired(&mut entries);
            if entries.contains_key(&id) {
                return Err(FormError::AlreadyExists(id));
            }
            if let Some(message) = validate_fields(&input.fields) {
                return Err(FormError::InvalidForm(message));
            }
            let form = FormInfo {
                id: id.clone(),
                session_id: input.session_id.clone(),
                title: input.title.clone(),
                metadata: input.metadata.clone(),
                fields: input.fields.clone(),
            };
            let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
            entries.insert(
                id.clone(),
                Entry {
                    form: form.clone(),
                    state: FormState::Pending,
                    settled_at: None,
                    tx: Some(tx),
                    seq,
                },
            );
            form
        };
        (self.emit)(ServerEvent::new(
            "form.created",
            json!({"form": form.to_json()}),
        ));
        if self.closed.load(Ordering::SeqCst) {
            let _ = self.cancel(&id, None).await;
        }
        Ok((form, rx))
    }

    pub async fn create(&self, input: FormCreateInput) -> Result<FormInfo, FormError> {
        Ok(self.create_entry(input).await?.0)
    }

    /// Creates the form and waits for settlement. Cancellation
    /// cancels the form (upstream `onInterrupt(cancel)`) and
    /// returns `Interrupted`; dropping the future also cancels via
    /// a drop guard, so timeouts/aborts never strand a form.
    pub async fn ask(
        self: &Arc<Self>,
        input: FormCreateInput,
        cancel: CancellationToken,
    ) -> Result<FormState, FormError> {
        let (form, mut rx) = self.create_entry(input).await?;
        let mut guard = AskCancelGuard {
            service: self.clone(),
            id: form.id.clone(),
            settled: false,
        };
        let outcome = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = self.cancel(&form.id, None).await;
                match self.state(&form.id).await {
                    Ok(FormState::Answered(answer)) => Ok(FormState::Answered(answer)),
                    _ => Err(FormError::Interrupted),
                }
            }
            result = &mut rx => {
                Ok(result.unwrap_or(FormState::Cancelled(None)))
            }
        };
        guard.settled = true;
        drop(guard);
        outcome
    }

    pub async fn get(&self, id: &str) -> Result<FormInfo, FormError> {
        let mut entries = self.entries.lock().await;
        Self::evict_expired(&mut entries);
        entries
            .get(id)
            .map(|entry| entry.form.clone())
            .ok_or_else(|| FormError::NotFound(id.to_string()))
    }

    pub async fn state(&self, id: &str) -> Result<FormState, FormError> {
        let mut entries = self.entries.lock().await;
        Self::evict_expired(&mut entries);
        entries
            .get(id)
            .map(|entry| entry.state.clone())
            .ok_or_else(|| FormError::NotFound(id.to_string()))
    }

    pub async fn list(&self, session_id: Option<&str>) -> Vec<FormInfo> {
        let mut entries = self.entries.lock().await;
        Self::evict_expired(&mut entries);
        let mut pending: Vec<&Entry> = entries
            .values()
            .filter(|entry| entry.state.is_pending())
            .filter(|entry| session_id.is_none_or(|s| entry.form.session_id == s))
            .collect();
        pending.sort_by_key(|entry| entry.seq);
        pending
            .into_iter()
            .map(|entry| entry.form.clone())
            .collect()
    }

    pub async fn reply(&self, id: &str, answer: Value) -> Result<(), FormError> {
        // Upstream publishes before settling state, under one
        // uninterruptible section; the emit closure is a non-blocking
        // broadcast send, safe to call under the lock here.
        let tx = {
            let mut entries = self.entries.lock().await;
            Self::evict_expired(&mut entries);
            let entry = entries
                .get_mut(id)
                .ok_or_else(|| FormError::NotFound(id.to_string()))?;
            if !entry.state.is_pending() {
                return Err(FormError::AlreadySettled(id.to_string()));
            }
            if let Some(message) = validate_answer(&entry.form.fields, &answer) {
                return Err(FormError::InvalidAnswer {
                    id: id.to_string(),
                    message,
                });
            }
            (self.emit)(ServerEvent::new(
                "form.replied",
                json!({
                    "id": id,
                    "sessionID": entry.form.session_id,
                    "answer": answer,
                }),
            ));
            entry.state = FormState::Answered(answer.clone());
            entry.settled_at = Some(Instant::now());
            entry.tx.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(FormState::Answered(answer));
        }
        Ok(())
    }

    pub async fn cancel(&self, id: &str, message: Option<&str>) -> Result<(), FormError> {
        let tx = {
            let mut entries = self.entries.lock().await;
            Self::evict_expired(&mut entries);
            let entry = entries
                .get_mut(id)
                .ok_or_else(|| FormError::NotFound(id.to_string()))?;
            if !entry.state.is_pending() {
                return Err(FormError::AlreadySettled(id.to_string()));
            }
            (self.emit)(ServerEvent::new(
                "form.cancelled",
                json!({"id": id, "sessionID": entry.form.session_id}),
            ));
            entry.state = FormState::Cancelled(message.map(str::to_string));
            entry.settled_at = Some(Instant::now());
            entry.tx.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(FormState::Cancelled(message.map(str::to_string)));
        }
        Ok(())
    }

    async fn cancel_pending_where(&self, matches_session: impl Fn(&str) -> bool) {
        let pending: Vec<String> = {
            let mut entries = self.entries.lock().await;
            Self::evict_expired(&mut entries);
            entries
                .iter()
                .filter(|(_, entry)| {
                    entry.state.is_pending() && matches_session(&entry.form.session_id)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in pending {
            let _ = self.cancel(&id, None).await;
        }
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cancel_pending_where(|_| true).await;
    }

    /// Cancels pending forms for a location reload without closing the
    /// service, matching upstream `LocationLifecycle.shutdown`.
    pub async fn cancel_pending(&self) {
        self.cancel_pending_where(|_| true).await;
    }

    /// Settles every pending form of a deleted session as cancelled
    /// (upstream interaction settlement on `session.deleted`).
    pub async fn cancel_session(&self, session_id: &str) {
        self.cancel_pending_where(|session| session == session_id)
            .await;
    }
}

// ---------------------------------------------------------------------------
// Validation (upstream validateFields / validateAnswer)

fn field_str<'a>(field: &'a Value, key: &str) -> Option<&'a str> {
    field.get(key).and_then(Value::as_str)
}

fn field_bool(field: &Value, key: &str) -> bool {
    field.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn validate_fields(fields: &[Value]) -> Option<String> {
    if fields.is_empty() {
        return Some("Form must have at least one field".to_string());
    }
    let mut earlier: HashMap<String, Value> = HashMap::new();
    let mut keys = std::collections::HashSet::new();
    for field in fields {
        let Some(key) = field_str(field, "key") else {
            return Some("Form field is missing a key".to_string());
        };
        if !keys.insert(key.to_string()) {
            return Some(format!("Duplicate form field key: {key}"));
        }
        if field_str(field, "type") == Some("external") {
            continue;
        }
        match field.get("when") {
            None => {}
            Some(Value::Array(whens)) => {
                for when in whens {
                    let Some(when_key) = when.get("key").and_then(Value::as_str) else {
                        return Some(format!(
                            "Form field condition must reference an earlier field: {key} -> "
                        ));
                    };
                    if !matches!(when.get("op").and_then(Value::as_str), Some("eq" | "neq")) {
                        return Some(format!(
                            "Form field condition has invalid op: {key} -> {when_key}"
                        ));
                    }
                    let Some(target) = earlier.get(when_key) else {
                        return Some(format!(
                            "Form field condition must reference an earlier field: {key} -> {when_key}"
                        ));
                    };
                    if let Some(message) = validate_when(when, target) {
                        return Some(format!("{message}: {key} -> {when_key}"));
                    }
                }
            }
            Some(_) => {
                return Some(format!("Form field conditions must be an array: {key}"));
            }
        }
        earlier.insert(key.to_string(), field.clone());
    }
    None
}

fn validate_when(when: &Value, target: &Value) -> Option<String> {
    let value = when.get("value");
    match field_str(target, "type") {
        Some("boolean") => {
            if !matches!(value, Some(Value::Bool(_))) {
                return Some("Form field condition value must be a boolean".to_string());
            }
        }
        Some("number") | Some("integer") => {
            if !matches!(value, Some(v) if v.is_number()) {
                return Some("Form field condition value must be a number".to_string());
            }
        }
        Some(_) => {
            let Some(text) = value.and_then(Value::as_str) else {
                return Some("Form field condition value must be a string".to_string());
            };
            let target_type = field_str(target, "type").unwrap_or_default();
            let closed = if target_type == "multiselect" {
                !field_bool(target, "custom")
            } else {
                target.get("options").is_some() && !field_bool(target, "custom")
            };
            if closed
                && !target
                    .get("options")
                    .and_then(Value::as_array)
                    .is_some_and(|options| {
                        options
                            .iter()
                            .any(|option| option.get("value").and_then(Value::as_str) == Some(text))
                    })
            {
                return Some(
                    "Form field condition value must be one of the field's options".to_string(),
                );
            }
        }
        None => {}
    }
    None
}

fn when_matches(when: &Value, value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let expected = when.get("value");
    let hit = match value {
        Value::Array(items) => expected.is_some_and(|e| items.contains(e)),
        _ => expected == Some(value),
    };
    match when.get("op").and_then(Value::as_str) {
        Some("neq") => !hit,
        _ => hit,
    }
}

fn is_active(field: &Value, answer: &Map<String, Value>) -> bool {
    let Some(whens) = field.get("when").and_then(Value::as_array) else {
        return true;
    };
    whens.iter().all(|when| {
        when_matches(
            when,
            when.get("key")
                .and_then(Value::as_str)
                .and_then(|k| answer.get(k)),
        )
    })
}

pub fn validate_answer(fields: &[Value], answer: &Value) -> Option<String> {
    let Some(answer) = answer.as_object() else {
        return Some("Form answer must be an object".to_string());
    };
    let known: std::collections::HashSet<&str> = fields
        .iter()
        .filter_map(|field| field_str(field, "key"))
        .collect();
    for key in answer.keys() {
        if !known.contains(key.as_str()) {
            return Some(format!("Unknown form field: {key}"));
        }
    }
    for field in fields {
        let Some(key) = field_str(field, "key") else {
            continue;
        };
        let value = answer.get(key);
        if field_str(field, "type") == Some("external") {
            if value != Some(&Value::Bool(true)) {
                return Some(format!("External form field must be acknowledged: {key}"));
            }
            continue;
        }
        let active = is_active(field, answer);
        let Some(value) = value else {
            if field_bool(field, "required") && active {
                return Some(format!("Missing required form field: {key}"));
            }
            continue;
        };
        if !active {
            return Some(format!("Form field is not active: {key}"));
        }
        if let Some(message) = validate_field(field, value) {
            return Some(message);
        }
    }
    None
}

fn option_values(field: &Value) -> Vec<String> {
    field
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    option
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn validate_field(field: &Value, value: &Value) -> Option<String> {
    let key = field_str(field, "key").unwrap_or_default();
    let required = field_bool(field, "required");
    match field_str(field, "type").unwrap_or_default() {
        "string" => {
            let Some(text) = value.as_str() else {
                return Some(format!("Expected string for form field: {key}"));
            };
            if required && text.is_empty() {
                return Some(format!("Missing required form field: {key}"));
            }
            // JS string length is UTF-16 code units.
            let utf16_len = text.encode_utf16().count() as u64;
            if let Some(min) = field.get("minLength").and_then(Value::as_u64)
                && utf16_len < min
            {
                return Some(format!("Form field is too short: {key}"));
            }
            if let Some(max) = field.get("maxLength").and_then(Value::as_u64)
                && utf16_len > max
            {
                return Some(format!("Form field is too long: {key}"));
            }
            if let Some(pattern) = field_str(field, "pattern") {
                match regex::Regex::new(pattern) {
                    Ok(re) => {
                        if !re.is_match(text) {
                            return Some(format!("Form field does not match pattern: {key}"));
                        }
                    }
                    Err(_) => return Some(format!("Form field has invalid pattern: {key}")),
                }
            }
            match field_str(field, "format") {
                Some("email") => {
                    let valid = {
                        let re = regex::Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").unwrap();
                        re.is_match(text)
                    };
                    if !valid {
                        return Some(format!("Expected email for form field: {key}"));
                    }
                }
                Some("uri") => {
                    if url::Url::parse(text).is_err() {
                        return Some(format!("Expected URI for form field: {key}"));
                    }
                }
                Some("date") => {
                    if !is_valid_date(text) {
                        return Some(format!("Expected date for form field: {key}"));
                    }
                }
                Some("date-time") if !is_valid_datetime(text) => {
                    return Some(format!("Expected date-time for form field: {key}"));
                }
                _ => {}
            }
            if field.get("options").is_some()
                && !field_bool(field, "custom")
                && !option_values(field).iter().any(|option| option == text)
            {
                return Some(format!("Invalid option for form field: {key}"));
            }
            None
        }
        "number" | "integer" => {
            let Some(number) = value.as_f64() else {
                return Some(format!("Expected number for form field: {key}"));
            };
            if !number.is_finite() {
                return Some(format!("Expected number for form field: {key}"));
            }
            if field_str(field, "type") == Some("integer") && number.fract() != 0.0 {
                return Some(format!("Expected integer for form field: {key}"));
            }
            if let Some(minimum) = field.get("minimum").and_then(Value::as_f64)
                && number < minimum
            {
                return Some(format!("Form field is too small: {key}"));
            }
            if let Some(maximum) = field.get("maximum").and_then(Value::as_f64)
                && number > maximum
            {
                return Some(format!("Form field is too large: {key}"));
            }
            None
        }
        "boolean" => {
            if !value.is_boolean() {
                return Some(format!("Expected boolean for form field: {key}"));
            }
            None
        }
        "multiselect" => {
            let Some(items) = value.as_array() else {
                return Some(format!("Expected string array for form field: {key}"));
            };
            let mut strings = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(text) => strings.push(text.to_string()),
                    None => return Some(format!("Expected string array for form field: {key}")),
                }
            }
            if required && strings.is_empty() {
                return Some(format!("Missing required form field: {key}"));
            }
            if let Some(min) = field.get("minItems").and_then(Value::as_u64)
                && (strings.len() as u64) < min
            {
                return Some(format!("Too few selections for form field: {key}"));
            }
            if let Some(max) = field.get("maxItems").and_then(Value::as_u64)
                && (strings.len() as u64) > max
            {
                return Some(format!("Too many selections for form field: {key}"));
            }
            if !field_bool(field, "custom") {
                let allowed = option_values(field);
                if strings.iter().any(|item| !allowed.contains(item)) {
                    return Some(format!("Invalid option for form field: {key}"));
                }
            }
            None
        }
        _ => Some(format!(
            "Unknown form field type: {}",
            field_str(field, "type").unwrap_or_default()
        )),
    }
}

fn is_valid_date(text: &str) -> bool {
    if !regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$")
        .unwrap()
        .is_match(text)
    {
        return false;
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok()
}

fn is_valid_datetime(text: &str) -> bool {
    // JS `new Date()` is lenient (date-only parses as UTC midnight);
    // cover RFC3339 plus the common naive shapes.
    chrono::DateTime::parse_from_rfc3339(text).is_ok()
        || chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").is_ok()
        || chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Arc<FormService> {
        FormService::new(Arc::new(|_| {}))
    }

    fn text_field(key: &str, required: bool) -> Value {
        json!({"key": key, "type": "string", "required": required})
    }

    #[tokio::test]
    async fn create_reply_cancel_lifecycle() {
        let forms = service();
        let created = forms
            .create(FormCreateInput {
                id: Some("frm_test1".to_string()),
                session_id: "ses-1".to_string(),
                title: "T".to_string(),
                metadata: None,
                fields: vec![text_field("name", true)],
            })
            .await
            .unwrap();
        assert_eq!(created.id, "frm_test1");
        let dup = forms
            .create(FormCreateInput {
                id: Some("frm_test1".to_string()),
                session_id: "ses-1".to_string(),
                title: "T".to_string(),
                metadata: None,
                fields: vec![text_field("name", true)],
            })
            .await
            .unwrap_err();
        assert!(matches!(dup, FormError::AlreadyExists(_)), "{dup:?}");

        assert_eq!(forms.list(Some("ses-1")).await.len(), 1);
        assert!(matches!(
            forms.state("frm_test1").await.unwrap(),
            FormState::Pending
        ));

        // Invalid answer: unknown field + missing required.
        let invalid = forms
            .reply("frm_test1", json!({"nope": "x"}))
            .await
            .unwrap_err();
        assert!(
            matches!(&invalid, FormError::InvalidAnswer { message, .. } if message == "Unknown form field: nope"),
            "{invalid:?}"
        );
        let missing = forms.reply("frm_test1", json!({})).await.unwrap_err();
        assert!(
            matches!(&missing, FormError::InvalidAnswer { message, .. } if message == "Missing required form field: name"),
            "{missing:?}"
        );

        forms
            .reply("frm_test1", json!({"name": "Ada"}))
            .await
            .unwrap();
        assert!(matches!(
            forms.state("frm_test1").await.unwrap(),
            FormState::Answered(ref answer) if answer["name"] == "Ada"
        ));
        let settled = forms
            .reply("frm_test1", json!({"name": "Bob"}))
            .await
            .unwrap_err();
        assert!(
            matches!(settled, FormError::AlreadySettled(_)),
            "{settled:?}"
        );
        // Settled forms leave the pending list.
        assert!(forms.list(None).await.is_empty());
    }

    #[tokio::test]
    async fn ask_resolves_on_reply_and_cancels_on_session() {
        let forms = service();
        let waiting = {
            let forms = forms.clone();
            tokio::spawn(async move {
                forms
                    .ask(
                        FormCreateInput {
                            id: Some("frm_wait".to_string()),
                            session_id: "ses-2".to_string(),
                            title: "T".to_string(),
                            metadata: None,
                            fields: vec![text_field("name", true)],
                        },
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if forms.get("frm_wait").await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        forms
            .reply("frm_wait", json!({"name": "Ada"}))
            .await
            .unwrap();
        let settled = waiting.await.unwrap().unwrap();
        assert!(matches!(settled, FormState::Answered(_)));
        assert!(matches!(
            forms.state("frm_wait").await.unwrap(),
            FormState::Answered(_)
        ));

        let cancel = CancellationToken::new();
        let waiting = {
            let forms = forms.clone();
            tokio::spawn(async move {
                forms
                    .ask(
                        FormCreateInput {
                            id: Some("frm_cancel".to_string()),
                            session_id: "ses-2".to_string(),
                            title: "T".to_string(),
                            metadata: None,
                            fields: vec![text_field("name", true)],
                        },
                        cancel,
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if forms.get("frm_cancel").await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Cancel via session settlement.
        forms.cancel_session("ses-2").await;
        let settled = waiting.await.unwrap().unwrap();
        assert!(matches!(settled, FormState::Cancelled(None)));
        assert!(matches!(
            forms.state("frm_cancel").await.unwrap(),
            FormState::Cancelled(None)
        ));
    }

    #[tokio::test]
    async fn ask_token_cancel_returns_interrupted_and_settles() {
        let forms = service();
        let token = CancellationToken::new();
        let waiting = {
            let forms = forms.clone();
            let token = token.clone();
            tokio::spawn(async move {
                forms
                    .ask(
                        FormCreateInput {
                            id: Some("frm_tok2".to_string()),
                            session_id: "ses-tok".to_string(),
                            title: "T".to_string(),
                            metadata: None,
                            fields: vec![text_field("name", true)],
                        },
                        token,
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if forms.get("frm_tok2").await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        token.cancel();
        let outcome = waiting.await.unwrap();
        assert!(
            matches!(outcome, Err(FormError::Interrupted)),
            "{outcome:?}"
        );
        assert!(matches!(
            forms.state("frm_tok2").await.unwrap(),
            FormState::Cancelled(None)
        ));
    }

    #[tokio::test]
    async fn retention_expires_settled_forms() {
        let forms = service();
        forms
            .create(FormCreateInput {
                id: Some("frm_old".to_string()),
                session_id: "ses-old".to_string(),
                title: "T".to_string(),
                metadata: None,
                fields: vec![text_field("name", true)],
            })
            .await
            .unwrap();
        forms
            .reply("frm_old", json!({"name": "Ada"}))
            .await
            .unwrap();
        {
            let mut entries = forms.entries.lock().await;
            let entry = entries.get_mut("frm_old").unwrap();
            entry.settled_at = Some(Instant::now() - Duration::from_secs(601));
        }
        assert!(matches!(
            forms.get("frm_old").await,
            Err(FormError::NotFound(_))
        ));
        // Id is reusable after expiry.
        forms
            .create(FormCreateInput {
                id: Some("frm_old".to_string()),
                session_id: "ses-old".to_string(),
                title: "T".to_string(),
                metadata: None,
                fields: vec![text_field("name", true)],
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn emits_created_and_replied_with_upstream_shapes() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::<ServerEvent>::new()));
        let sink = captured.clone();
        let forms = FormService::new(Arc::new(move |event: ServerEvent| {
            sink.lock().unwrap().push(event);
        }));
        forms
            .create(FormCreateInput {
                id: Some("frm_emit".to_string()),
                session_id: "ses-emit".to_string(),
                title: "T".to_string(),
                metadata: None,
                fields: vec![text_field("name", true)],
            })
            .await
            .unwrap();
        forms
            .reply("frm_emit", json!({"name": "Ada"}))
            .await
            .unwrap();
        let events = captured.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "form.created");
        assert_eq!(events[0].data["form"]["sessionID"], "ses-emit");
        assert_eq!(events[0].data["form"]["id"], "frm_emit");
        assert_eq!(events[1].event, "form.replied");
        assert_eq!(events[1].data["id"], "frm_emit");
        assert_eq!(events[1].data["sessionID"], "ses-emit");
        assert_eq!(events[1].data["answer"]["name"], "Ada");
    }

    #[tokio::test]
    async fn cancel_pending_cancels_forms_without_closing_service() {
        let forms = FormService::new(Arc::new(|_| {}));
        let handle = {
            let forms = forms.clone();
            tokio::spawn(async move {
                forms
                    .ask(
                        FormCreateInput {
                            id: Some("frm_reload".to_string()),
                            session_id: "ses-reload".to_string(),
                            title: "Reload".to_string(),
                            metadata: None,
                            fields: vec![text_field("name", true)],
                        },
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if !forms.list(None).await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(forms.list(None).await.len(), 1);
        forms.cancel_pending().await;
        assert!(matches!(
            handle.await.unwrap(),
            Ok(FormState::Cancelled(None))
        ));
        assert!(forms.list(None).await.is_empty());
        let next = {
            let forms = forms.clone();
            tokio::spawn(async move {
                forms
                    .ask(
                        FormCreateInput {
                            id: Some("frm_after_reload".to_string()),
                            session_id: "ses-reload".to_string(),
                            title: "After".to_string(),
                            metadata: None,
                            fields: vec![text_field("name", true)],
                        },
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if !forms.list(None).await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        forms
            .reply("frm_after_reload", json!({"name": "Ada"}))
            .await
            .unwrap();
        assert!(matches!(next.await.unwrap(), Ok(FormState::Answered(_))));
    }

    #[test]
    fn validation_covers_when_and_types() {
        // when referencing non-earlier field rejected at create-time validation.
        let bad = validate_fields(&[
            json!({"key": "a", "type": "string", "when": [{"key": "b", "op": "eq", "value": "x"}]}),
            text_field("b", false),
        ]);
        assert_eq!(
            bad.as_deref(),
            Some("Form field condition must reference an earlier field: a -> b")
        );
        // Inactive required field is not demanded; active answer to inactive field rejected.
        let fields = vec![
            json!({"key": "kind", "type": "string"}),
            json!({"key": "extra", "type": "string", "required": true, "when": [{"key": "kind", "op": "eq", "value": "full"}]}),
        ];
        assert_eq!(validate_answer(&fields, &json!({"kind": "basic"})), None);
        assert_eq!(
            validate_answer(&fields, &json!({"kind": "basic", "extra": "x"})),
            Some("Form field is not active: extra".to_string())
        );
        assert_eq!(
            validate_answer(&fields, &json!({"kind": "full"})),
            Some("Missing required form field: extra".to_string())
        );
        // Pattern + format.
        let pattern_fields =
            vec![json!({"key": "code", "type": "string", "pattern": "^[A-Z]{2}$"})];
        assert_eq!(
            validate_answer(&pattern_fields, &json!({"code": "ab"})),
            Some("Form field does not match pattern: code".to_string())
        );
        // Invalid regex pattern surfaces its own message.
        let bad_pattern = vec![json!({"key": "code", "type": "string", "pattern": "("})];
        assert_eq!(
            validate_answer(&bad_pattern, &json!({"code": "ab"})),
            Some("Form field has invalid pattern: code".to_string())
        );
        // External fields must be acknowledged with exactly true.
        let external =
            vec![json!({"key": "auth", "type": "external", "url": "https://example.com/auth"})];
        assert_eq!(
            validate_answer(&external, &json!({})),
            Some("External form field must be acknowledged: auth".to_string())
        );
        assert_eq!(validate_answer(&external, &json!({"auth": true})), None);
        // Multiselect ranges + closed options.
        let multi = vec![json!({
            "key": "tags", "type": "multiselect", "minItems": 2, "maxItems": 3,
            "options": [{"value": "a", "label": "A"}, {"value": "b", "label": "B"}, {"value": "c", "label": "C"}],
        })];
        assert_eq!(
            validate_answer(&multi, &json!({"tags": ["a"]})),
            Some("Too few selections for form field: tags".to_string())
        );
        assert_eq!(
            validate_answer(&multi, &json!({"tags": ["a", "nope"]})),
            Some("Invalid option for form field: tags".to_string())
        );
        assert_eq!(validate_answer(&multi, &json!({"tags": ["a", "b"]})), None);
        // Formats.
        let email = vec![json!({"key": "e", "type": "string", "format": "email"})];
        assert_eq!(
            validate_answer(&email, &json!({"e": "not-an-email"})),
            Some("Expected email for form field: e".to_string())
        );
        let date = vec![json!({"key": "d", "type": "string", "format": "date"})];
        assert_eq!(
            validate_answer(&date, &json!({"d": "2024-02-30"})),
            Some("Expected date for form field: d".to_string())
        );
        assert_eq!(validate_answer(&date, &json!({"d": "2024-02-29"})), None);
        // neq + unanswered cascade.
        let neq_fields = vec![
            json!({"key": "kind", "type": "string"}),
            json!({"key": "extra", "type": "string", "required": true, "when": [{"key": "kind", "op": "neq", "value": "basic"}]}),
        ];
        assert_eq!(
            validate_answer(&neq_fields, &json!({"kind": "basic"})),
            None
        );
        assert_eq!(
            validate_answer(&neq_fields, &json!({"kind": "full"})),
            Some("Missing required form field: extra".to_string())
        );
        // Create-time: empty fields + duplicate keys.
        assert_eq!(
            validate_fields(&[]),
            Some("Form must have at least one field".to_string())
        );
        assert_eq!(
            validate_fields(&[text_field("a", false), text_field("a", false)]),
            Some("Duplicate form field key: a".to_string())
        );
    }
}
