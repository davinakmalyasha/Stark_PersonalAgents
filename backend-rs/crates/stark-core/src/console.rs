//! OpenCode Console sign-in + usage limits — ports of upstream
//! `packages/core/src/plugin/provider/opencode.ts` (device OAuth
//! method + refresh + remote-config classification),
//! `packages/core/src/console-access.ts` (server/headers), and
//! `packages/core/src/usage-limits.ts` (budgets + Go allowance).
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/plugin/provider/opencode.ts): there is no
//! provider plugin host, so the Console remote config
//! (`/api/v2/config` provider/policy merge, instructions/skills
//! lists, watches/artifacts sync, web search) is NOT applied here —
//! only the sign-in lifecycle, credential metadata/refresh, config
//! transport classification, and usage limits. The fetch itself is
//! provided (`fetch_remote_config`) for the Console stack slice.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use stark_store::ChatStore;

/// Console-access primitives live in stark-store (below tools);
/// re-exported here for existing callers.
pub use stark_store::console_access::{
    DEFAULT_SERVER, INTEGRATION_ID, console_headers, console_server, effective_console_credential,
    normalize_server, refresh_console_credential,
};
/// Upstream device method id (`Integration.MethodID.make("device")`).
pub const DEVICE_METHOD_ID: &str = "device";
/// Upstream `clientID`.
const CLIENT_ID: &str = "opencode-cli";
const USER_AGENT: &str = concat!("Stark/", env!("CARGO_PKG_VERSION"));

fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(USER_AGENT)
        // Upstream `follow`: at most 5 redirects.
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| error.to_string())
}

fn origin_of(server: &str) -> String {
    reqwest::Url::parse(server)
        .map(|url| {
            let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
            if let Some(port) = url.port() {
                out.push_str(&format!(":{port}"));
            }
            out
        })
        .unwrap_or_else(|_| server.to_string())
}

// ---------------------------------------------------------------------------
// Registration

/// The `opencode` integration info (upstream `OpencodePlugin`
/// transform: name "OpenCode", device oauth method with hidden server
/// form, service-account key method).
pub fn opencode_integration_info() -> Value {
    json!({
        "id": INTEGRATION_ID,
        "name": "OpenCode",
        "metadata": {"source": "console"},
        "methods": [
            {
                "id": DEVICE_METHOD_ID,
                "type": "oauth",
                "label": "OpenCode account",
                "form": [
                    {
                        "key": "server",
                        "type": "string",
                        "format": "uri",
                        "hidden": true,
                        "default": DEFAULT_SERVER,
                    }
                ],
            },
            {"type": "key", "label": "API key (service account)"},
        ],
        "connections": [],
    })
}

// ---------------------------------------------------------------------------
// Device OAuth flow

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
) -> Result<(reqwest::StatusCode, Value), String> {
    let response = client
        .post(url)
        .header("accept", "application/json")
        .json(body)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, value))
}

async fn get_bearer(client: &reqwest::Client, url: &str, token: &str) -> Result<Value, String> {
    let response = client
        .get(url)
        .header("accept", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("GET {url} failed with {}", response.status()));
    }
    response
        .json::<Value>()
        .await
        .map_err(|error| error.to_string())
}

/// Upstream `opencode` OAuth `revoke`: removing a Console credential
/// also ends the remote sessions issued from its refresh token. A
/// failed revoke is logged by the caller and the local credential is
/// still removed; an unrevoked token expires unused.
pub async fn revoke_console_credential(value: &Value) -> Result<(), String> {
    if value.get("type").and_then(Value::as_str) != Some("oauth") {
        return Ok(());
    }
    let refresh = value
        .get("refresh")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if refresh.is_empty() {
        return Ok(());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .post(format!("{}/auth/oauth/revoke", console_server(value)))
        .form(&[
            ("token", refresh),
            ("token_type_hint", "refresh_token"),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("revoke failed with HTTP {}", response.status()));
    }
    Ok(())
}

/// Upstream `credential()` identity resolution: user + orgs fetched
/// with the fresh access token; org = token's org_id match, else the
/// first org sorted by (name, id).
async fn resolve_identity(
    client: &reqwest::Client,
    server: &str,
    token: &Value,
) -> Result<Value, String> {
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let user_url = format!("{server}/api/user");
    let orgs_url = format!("{server}/api/orgs");
    let (user, orgs) = tokio::try_join!(
        get_bearer(client, &user_url, &access),
        get_bearer(client, &orgs_url, &access),
    )?;
    let org_id = token.get("org_id").and_then(Value::as_str);
    let org_list = orgs.as_array().cloned().unwrap_or_default();
    let org = match org_id {
        Some(wanted) => org_list
            .iter()
            .find(|org| org.get("id").and_then(Value::as_str) == Some(wanted))
            .cloned()
            .ok_or_else(|| format!("OpenCode organization not found: {wanted}"))?,
        None => {
            let mut sorted = org_list.clone();
            sorted.sort_by(|a, b| {
                let an = a.get("name").and_then(Value::as_str).unwrap_or("");
                let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
                an.cmp(bn).then_with(|| {
                    a.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .cmp(b.get("id").and_then(Value::as_str).unwrap_or(""))
                })
            });
            sorted.into_iter().next().unwrap_or(Value::Null)
        }
    };
    let expires = chrono::Utc::now().timestamp_millis()
        + token.get("expires_in").and_then(Value::as_i64).unwrap_or(0) * 1000;
    let mut metadata = json!({
        "server": server,
        "accountID": user.get("id").and_then(Value::as_str).unwrap_or_default(),
        "email": user.get("email").and_then(Value::as_str).unwrap_or_default(),
    });
    if let Some(id) = org.get("id").and_then(Value::as_str) {
        metadata["orgID"] = json!(id);
    }
    if let Some(name) = org.get("name").and_then(Value::as_str) {
        metadata["orgName"] = json!(name);
    }
    Ok(json!({
        "type": "oauth",
        "methodID": DEVICE_METHOD_ID,
        "access": access,
        "refresh": token.get("refresh_token").and_then(Value::as_str).unwrap_or_default(),
        "expires": expires,
        "metadata": metadata,
    }))
}

/// Device authorization started (upstream `oauth().authorize` result).
pub struct DeviceBegin {
    pub server: String,
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub interval_secs: i64,
    pub expires_secs: i64,
}

async fn begin_device(client: &reqwest::Client, server: &str) -> Result<DeviceBegin, String> {
    let (status, device) = post_json(
        client,
        &format!("{server}/auth/device/code"),
        &json!({"client_id": CLIENT_ID, "supports_org_scope": true}),
    )
    .await?;
    if !status.is_success() {
        return Err(format!("device authorization request failed with {status}"));
    }
    let uri_complete = device
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let base = reqwest::Url::parse(&format!("{server}/")).map_err(|error| error.to_string())?;
    let verification = base
        .join(uri_complete)
        .map_err(|_| "Invalid device verification URL: expected HTTP(S)".to_string())?;
    if verification.scheme() != "http" && verification.scheme() != "https" {
        return Err("Invalid device verification URL: expected HTTP(S)".to_string());
    }
    Ok(DeviceBegin {
        server: server.to_string(),
        device_code: device
            .get("device_code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        user_code: device
            .get("user_code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        verification_url: verification.to_string(),
        interval_secs: device
            .get("interval")
            .and_then(Value::as_i64)
            .unwrap_or(5)
            .max(1),
        expires_secs: device
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(600),
    })
}

/// Upstream `poll`: sleep `wait`, exchange the device code; pending
/// loops, slow_down adds 5s, anything else that isn't a token fails
/// with `Device authorization failed: <error>`. `sleep`/`cancel` are
/// injected so tests (and attempt cancellation) drive the loop.
async fn poll_credential<F, Fut>(
    client: &reqwest::Client,
    server: &str,
    device_code: &str,
    initial_wait: Duration,
    mut sleep: F,
) -> Result<Value, String>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut wait = initial_wait;
    loop {
        sleep(wait).await?;
        let (_, result) = post_json(
            client,
            &format!("{server}/auth/device/token"),
            &json!({
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                "device_code": device_code,
                "client_id": CLIENT_ID,
            }),
        )
        .await?;
        if result.get("access_token").is_some() {
            return resolve_identity(client, server, &result).await;
        }
        match result.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => wait += Duration::from_secs(5),
            Some(other) => return Err(format!("Device authorization failed: {other}")),
            None => return Err("Device authorization failed: unknown error".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Device attempts (upstream Integration.Attempt surface, auto mode)

#[derive(Clone, Debug)]
enum DeviceAttemptState {
    Pending,
    Complete,
    Failed(String),
    Expired,
}

struct DeviceAttempt {
    state: DeviceAttemptState,
    created_ms: i64,
    expires_ms: i64,
    abort: Option<tokio::task::AbortHandle>,
}

fn device_attempts()
-> &'static std::sync::Mutex<BTreeMap<String, Arc<std::sync::Mutex<DeviceAttempt>>>> {
    static ATTEMPTS: std::sync::OnceLock<
        std::sync::Mutex<BTreeMap<String, Arc<std::sync::Mutex<DeviceAttempt>>>>,
    > = std::sync::OnceLock::new();
    ATTEMPTS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

fn new_attempt_id() -> String {
    let now = chrono::Utc::now().timestamp_millis();
    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
    format!("con_{now:x}{rand:06x}")
}

fn attempt_time(created_ms: i64, expires_ms: i64) -> Value {
    json!({"created": created_ms, "expires": expires_ms})
}

/// Normalized server for a connect answer (upstream authorize reads
/// `answer.server ?? defaultServer`, then `normalizeServer`).
fn answer_server(answer: Option<&Value>) -> Result<String, String> {
    let raw = answer
        .and_then(|answer| {
            answer
                .get("server")
                .and_then(Value::as_str)
                .filter(|server| !server.trim().is_empty())
        })
        .unwrap_or(DEFAULT_SERVER);
    normalize_server(raw).map_err(|_| format!("Invalid OpenCode server URL: {raw}"))
}

/// Begins a Console device sign-in attempt: posts the device code
/// request and spawns the poll loop, which stores the oauth
/// credential (`methodID: device`) on success. Returns the upstream
/// `Integration.Attempt` shape (auto mode; no paste for device flow).
pub async fn begin_device_attempt(
    store: &ChatStore,
    answer: Option<&Value>,
    label: Option<String>,
) -> Result<Value, String> {
    let server = answer_server(answer)?;
    let client = http()?;
    let begin = begin_device(&client, &server).await?;
    let now = chrono::Utc::now().timestamp_millis();
    // Upstream attempt lifetime is a fixed 10 minutes
    // (`Integration` attempt expiry), independent of the device code's
    // own expires_in.
    let expires = now + 10 * 60 * 1000;
    let _ = begin.expires_secs;
    let attempt_id = new_attempt_id();
    let entry = Arc::new(std::sync::Mutex::new(DeviceAttempt {
        state: DeviceAttemptState::Pending,
        created_ms: now,
        expires_ms: expires,
        abort: None,
    }));
    device_attempts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(attempt_id.clone(), entry.clone());
    let store = store.clone();
    let flow_server = begin.server.clone();
    let flow_code = begin.device_code.clone();
    let entry_task = entry.clone();
    let abort = tokio::spawn(async move {
        let client = match http() {
            Ok(client) => client,
            Err(error) => {
                settle(&entry_task, DeviceAttemptState::Failed(error));
                return;
            }
        };
        let interval = Duration::from_secs(begin.interval_secs.max(1) as u64);
        let result = poll_credential(
            &client,
            &flow_server,
            &flow_code,
            interval,
            |wait| async move {
                tokio::time::sleep(wait).await;
                Ok::<(), String>(())
            },
        )
        .await;
        match result {
            Ok(credential) => {
                let label = label.unwrap_or_else(|| {
                    credential
                        .get("metadata")
                        .and_then(|metadata| metadata.get("orgName"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| "OpenCode account".to_string())
                });
                let id = crate::integrations::new_credential_id();
                match store
                    .credential_create(&id, INTEGRATION_ID, &label, &credential, true)
                    .await
                {
                    Ok(()) => settle(&entry_task, DeviceAttemptState::Complete),
                    Err(error) => {
                        settle(&entry_task, DeviceAttemptState::Failed(error.to_string()))
                    }
                }
            }
            Err(error) => settle(&entry_task, DeviceAttemptState::Failed(error)),
        }
    });
    if let Ok(mut guard) = entry.lock() {
        guard.abort = Some(abort.abort_handle());
    }
    Ok(json!({
        "attemptID": attempt_id,
        "url": begin.verification_url,
        "instructions": format!("Enter code: {}", begin.user_code),
        "mode": "auto",
        "time": attempt_time(now, expires),
    }))
}

fn settle(entry: &Arc<std::sync::Mutex<DeviceAttempt>>, state: DeviceAttemptState) {
    if let Ok(mut guard) = entry.lock()
        && matches!(guard.state, DeviceAttemptState::Pending)
    {
        guard.state = state;
    }
}

fn device_attempt_entry(attempt_id: &str) -> Option<Arc<std::sync::Mutex<DeviceAttempt>>> {
    device_attempts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(attempt_id)
        .cloned()
}

/// Current device attempt status (`Integration.AttemptStatus`).
pub fn device_attempt_status(attempt_id: &str) -> Option<Value> {
    let entry = device_attempt_entry(attempt_id)?;
    let mut guard = entry.lock().unwrap_or_else(|p| p.into_inner());
    let now = chrono::Utc::now().timestamp_millis();
    if matches!(guard.state, DeviceAttemptState::Pending) && now > guard.expires_ms {
        guard.state = DeviceAttemptState::Expired;
        if let Some(abort) = &guard.abort {
            abort.abort();
        }
    }
    let time = attempt_time(guard.created_ms, guard.expires_ms);
    Some(match &guard.state {
        DeviceAttemptState::Pending => json!({"status": "pending", "time": time}),
        DeviceAttemptState::Complete => json!({"status": "complete", "time": time}),
        DeviceAttemptState::Failed(message) => {
            json!({"status": "failed", "message": message, "time": time})
        }
        DeviceAttemptState::Expired => json!({"status": "expired", "time": time}),
    })
}

pub fn cancel_device_attempt(attempt_id: &str) -> bool {
    let Some(entry) = device_attempt_entry(attempt_id) else {
        return false;
    };
    if let Ok(guard) = entry.lock()
        && let Some(abort) = &guard.abort
    {
        abort.abort();
    }
    device_attempts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(attempt_id);
    true
}

// ---------------------------------------------------------------------------
// Refresh

// ---------------------------------------------------------------------------
// Refresh (implementation in stark_store::console_access; re-exported
// above). Remote config classification (transport half of fetchConfig)

/// Classified `GET /api/v2/config` outcome (upstream `fetchConfig`):
/// config document plus the three capability header flags.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteConfig {
    pub document: Option<Value>,
    pub watches: bool,
    pub lists: bool,
    pub artifacts: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteConfigError {
    /// SSO required (upstream `SsoRequiredError`): organization for
    /// the message plus the sign-in URL for connection status.
    SsoRequired {
        organization: Option<String>,
        url: String,
    },
    /// Session revoked/expired; only a new device login recovers.
    SignedOut,
    /// Anything else (transient).
    Other(String),
}

impl std::fmt::Display for RemoteConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteConfigError::SsoRequired { organization, .. } => write!(
                f,
                "Sign in with SSO again to use {}.",
                organization
                    .as_deref()
                    .unwrap_or("your OpenCode Console organization")
            ),
            RemoteConfigError::SignedOut => {
                write!(f, "Reconnect OpenCode Console to continue.")
            }
            RemoteConfigError::Other(message) => write!(f, "{message}"),
        }
    }
}

async fn console_get(
    client: &reqwest::Client,
    value: &Value,
    path: &str,
) -> Result<(reqwest::StatusCode, Vec<(String, String)>, Value), RemoteConfigError> {
    let server = console_server(value);
    let mut request = client
        .get(format!("{server}{path}"))
        .header("accept", "application/json");
    for (name, header_value) in console_headers(value) {
        request = request.header(name, header_value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| RemoteConfigError::Other(error.to_string()))?;
    let status = response.status();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, headers, body))
}

fn header_present(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(key, _)| key == name)
}

fn sso_url(server: &str, connection_id: &str) -> Result<String, RemoteConfigError> {
    let base = normalize_server(server).map_err(RemoteConfigError::Other)?;
    let origin = origin_of(&base);
    let path = base[origin.len()..].trim_end_matches('/');
    Ok(format!(
        "{base}/auth/sso/{}/start?redirectTo={}",
        percent_encode(connection_id),
        percent_encode(&format!("{path}/"))
    ))
}

fn percent_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for byte in text.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 15) as usize] as char);
        }
    }
    out
}

fn organization_name(value: &Value) -> Option<String> {
    value
        .get("metadata")
        .and_then(|metadata| metadata.get("orgName"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// Fetches and classifies the Console remote config (upstream
/// `fetchConfig`): 404 → no document; 401 + `Unauthorized` → signed
/// out; 403 + SSO body → SSO-required with URL; header flags for
/// watches/lists/artifacts. 5s timeout like upstream.
pub async fn fetch_remote_config(value: &Value) -> Result<RemoteConfig, RemoteConfigError> {
    let client = http().map_err(RemoteConfigError::Other)?;
    let work = async {
        let (status, headers, body) = console_get(&client, value, "/api/v2/config").await?;
        if status.as_u16() == 404 {
            return Ok(RemoteConfig {
                document: None,
                watches: header_present(&headers, "x-opencode-event-watches"),
                lists: header_present(&headers, "x-opencode-instructions-skills"),
                artifacts: header_present(&headers, "x-opencode-artifacts"),
            });
        }
        if status.as_u16() == 401
            && body.get("_tag").and_then(Value::as_str) == Some("Unauthorized")
        {
            return Err(RemoteConfigError::SignedOut);
        }
        if status.as_u16() == 403
            && body.get("_tag").and_then(Value::as_str) == Some("SsoRequired")
            && body.get("orgId").and_then(Value::as_str).is_some()
            && let Some(connection_id) = body.get("connectionId").and_then(Value::as_str)
        {
            let server = console_server(value);
            let url = sso_url(&server, connection_id)?;
            return Err(RemoteConfigError::SsoRequired {
                organization: organization_name(value),
                url,
            });
        }
        if !status.is_success() {
            return Err(RemoteConfigError::Other(format!(
                "Console config request failed with {status}"
            )));
        }
        Ok(RemoteConfig {
            document: Some(body),
            watches: header_present(&headers, "x-opencode-event-watches"),
            lists: header_present(&headers, "x-opencode-instructions-skills"),
            artifacts: header_present(&headers, "x-opencode-artifacts"),
        })
    };
    tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .map_err(|_| RemoteConfigError::Other("Console config request timed out".to_string()))?
}

// ---------------------------------------------------------------------------
// Usage limits (upstream UsageLimits.get)

fn rfc3339_to_ms(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

fn meter(value: &Value) -> Value {
    json!({
        "percent": value.get("percent").and_then(Value::as_f64).unwrap_or(0.0),
        "limited": value.get("status").and_then(Value::as_str) == Some("rate-limited"),
        "resetsAt": rfc3339_to_ms(value.get("resetsAt").unwrap_or(&Value::Null)).unwrap_or(0),
    })
}

async fn read_budgets(client: &reqwest::Client, value: &Value) -> Result<Vec<Value>, String> {
    let server = console_server(value);
    let (status, _, body) = console_get(client, value, "/api/policies/current-budgets")
        .await
        .map_err(|error| error.to_string())?;
    if status.as_u16() == 403 {
        return Ok(Vec::new());
    }
    if !status.is_success() {
        return Err(format!("Console budgets request failed with {status}"));
    }
    let _ = &server;
    let budgets = body.as_array().cloned().unwrap_or_default();
    Ok(budgets
        .iter()
        .map(|budget| {
            let mut out = json!({
                "id": budget.get("ruleID").and_then(Value::as_str).unwrap_or_default(),
                "limit": budget.get("limitDollars").and_then(Value::as_f64).unwrap_or(0.0),
                "spent": budget.get("spentDollars").and_then(Value::as_f64).unwrap_or(0.0),
                "scope": budget.get("scope").and_then(Value::as_str).unwrap_or_default(),
                "per": budget.get("per").and_then(Value::as_str).unwrap_or_default(),
                "coverage": budget.get("coverage").and_then(Value::as_str).unwrap_or_default(),
                "models": (budget.get("models").and_then(Value::as_array).cloned().unwrap_or_default())
                    .iter()
                    .map(|model| {
                        let mut entry = json!({
                            "providerID": model.get("providerID").and_then(Value::as_str).unwrap_or_default(),
                            "modelID": model.get("modelID").and_then(Value::as_str).unwrap_or_default(),
                            "name": model.get("name").and_then(Value::as_str).unwrap_or_default(),
                        });
                        if let Some(spent) = model.get("spentDollars").and_then(Value::as_f64) {
                            entry["spent"] = json!(spent);
                        }
                        entry
                    })
                    .collect::<Vec<_>>(),
                "vendors": (budget.get("vendors").and_then(Value::as_array).cloned().unwrap_or_default())
                    .iter()
                    .filter_map(|vendor| vendor.get("name").and_then(Value::as_str).map(str::to_string))
                    .collect::<Vec<_>>(),
                "picked": budget.get("picked").and_then(Value::as_bool).unwrap_or(false),
                "shared": budget.get("shared").and_then(Value::as_bool).unwrap_or(false),
                "resetsAt": rfc3339_to_ms(budget.get("resetsAt").unwrap_or(&Value::Null)).unwrap_or(0),
            });
            if let Some(price) = budget.get("inputPriceAtLeast").and_then(Value::as_f64) {
                out["inputPriceAtLeast"] = json!(price);
            }
            out
        })
        .collect())
}

async fn read_go(
    client: &reqwest::Client,
    value: &Value,
    workspace_id: &str,
) -> Result<Option<Value>, String> {
    let server = console_server(value);
    let origin = origin_of(&server);
    let token = if value.get("type").and_then(Value::as_str) == Some("oauth") {
        value
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or_default()
    } else {
        value.get("key").and_then(Value::as_str).unwrap_or_default()
    };
    let response = client
        .get(format!("{origin}/zen/go/v1/usage"))
        .header("accept", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("x-opencode-org-id", workspace_id)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.status().as_u16() == 403 {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "Go usage request failed with {}",
            response.status()
        ));
    }
    let body = response
        .json::<Value>()
        .await
        .map_err(|error| error.to_string())?;
    let usage = body.get("usage").cloned().unwrap_or(Value::Null);
    Ok(Some(json!({
        "rolling": meter(usage.get("rolling").unwrap_or(&Value::Null)),
        "weekly": meter(usage.get("weekly").unwrap_or(&Value::Null)),
        "monthly": meter(usage.get("monthly").unwrap_or(&Value::Null)),
    })))
}

/// Upstream `UsageLimits.get`: `Ok(None)` when not signed in to a
/// workspace (no credential, external, or no orgID), `Ok(Some(info))`
/// otherwise, `Err` on fetch failure (→ 503 upstream).
pub async fn usage_limits(store: &ChatStore) -> Result<Option<Value>, String> {
    let Some(record) = store
        .credential_active(INTEGRATION_ID)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if record.value.get("type").and_then(Value::as_str) == Some("external") {
        return Ok(None);
    }
    let Some(workspace_id) = record
        .value
        .get("metadata")
        .and_then(|metadata| metadata.get("orgID"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let value = effective_console_credential(store, &record).await?;
    let server = console_server(&value);
    let client = http()?;
    let work = async {
        // Upstream fetches budgets + Go concurrently (concurrency: 2).
        let (budgets, go) = tokio::try_join!(
            read_budgets(&client, &value),
            read_go(&client, &value, &workspace_id)
        )?;
        let mut workspace = serde_json::Map::new();
        workspace.insert("id".to_string(), json!(workspace_id));
        if let Some(name) = value
            .get("metadata")
            .and_then(|metadata| metadata.get("orgName"))
            .and_then(Value::as_str)
        {
            workspace.insert("name".to_string(), json!(name.to_string()));
        }
        workspace.insert(
            "usageURL".to_string(),
            json!(format!("{server}/{workspace_id}/activity/overview")),
        );
        let mut info = serde_json::Map::new();
        info.insert("workspace".to_string(), Value::Object(workspace));
        if let Some(go) = go {
            info.insert("go".to_string(), go);
        }
        info.insert("budgets".to_string(), json!(budgets));
        Ok::<Value, String>(Value::Object(info))
    };
    match tokio::time::timeout(Duration::from_secs(15), work).await {
        Ok(result) => result.map(Some),
        Err(_) => Err("OpenCode Console usage limits timed out".to_string()),
    }
}

// Active Console credential value (refresh in
// stark_store::console_access, re-exported above).
// ---------------------------------------------------------------------------
// Remote config application (upstream `ConfigIntegration.make` +
// the plugin's publish/load/snapshot poll, minus the provider
// plugin host: applied into Stark's layered documents, the
// providers file view, and the MCP server layer instead).

/// Upstream policy-filtered statement kept only when action/effect
/// are known values (newer remote sources may extend either enum).
fn policy_known(policy: &Value) -> bool {
    const ACTIONS: &[&str] = &[
        "provider.use",
        "tool.use",
        "experimental.tool.auto",
        "experimental.permission.save",
        "experimental.server.pair",
        "integration.connect",
        "integration.use",
        "mcp.use",
        "skill.use",
        "plugin.use",
        "websearch.use",
    ];
    const EFFECTS: &[&str] = &["allow", "deny", "ask"];
    let action_ok = policy
        .get("action")
        .and_then(Value::as_str)
        .is_none_or(|action| ACTIONS.contains(&action));
    let effect_ok = policy
        .get("effect")
        .and_then(Value::as_str)
        .is_none_or(|effect| EFFECTS.contains(&effect));
    action_ok && effect_ok
}

fn strip_credential_settings(settings: &Value) -> Value {
    match settings.as_object() {
        Some(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "apiKey" | "authToken" | "accessToken"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        None => settings.clone(),
    }
}

fn valid_duration_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let split = trimmed
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(trimmed.len());
    let (number, unit) = trimmed.split_at(split);
    if number.is_empty()
        || !number
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
        || number.matches('.').count() > 1
        || number.starts_with('.')
        || number.ends_with('.')
        || number.parse::<f64>().is_err()
        || !matches!(unit, "ms" | "s" | "m" | "h" | "d")
    {
        return false;
    }
    true
}

fn valid_percent_text(text: &str) -> bool {
    let Some(number) = text.strip_suffix('%') else {
        return false;
    };
    if number.is_empty()
        || number.matches('.').count() > 1
        || number.starts_with('.')
        || number.ends_with('.')
        || number.starts_with('0')
    {
        return false;
    }
    number
        .parse::<f64>()
        .is_ok_and(|value| (1.0..100.0).contains(&value))
}

fn positive_int(value: &Value) -> Option<i64> {
    value.as_i64().filter(|value| *value > 0)
}

fn non_negative_int(value: &Value) -> Option<i64> {
    value.as_i64().filter(|value| *value >= 0)
}

fn normalize_model_selection(
    value: &Value,
    providers: &serde_json::Map<String, Value>,
) -> Option<Value> {
    let (provider_id, model_id, variant) = match value {
        Value::String(text) => {
            let (main, variant) = match text.split_once('#') {
                Some((main, variant)) => (main, Some(variant.to_string())),
                None => (text.as_str(), None),
            };
            let (provider, model) = main.split_once('/')?;
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            (
                provider.to_string(),
                model.to_string(),
                variant.filter(|variant| !variant.is_empty()),
            )
        }
        Value::Object(object) => {
            let provider = object.get("providerID")?.as_str()?.to_string();
            let model = object.get("model")?.as_str()?.to_string();
            let variant = match object.get("variant") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
                Some(_) => return None,
            };
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            (provider, model, variant)
        }
        _ => return None,
    };
    if !providers.contains_key(&provider_id) {
        return None;
    }
    let mut out = serde_json::Map::new();
    out.insert("providerID".to_string(), json!(provider_id));
    out.insert("model".to_string(), json!(model_id));
    if let Some(variant) = variant {
        out.insert("variant".to_string(), json!(variant));
    }
    Some(Value::Object(out))
}

fn sanitize_compaction(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut out = serde_json::Map::new();
    if let Some(auto) = object.get("auto") {
        out.insert("auto".to_string(), json!(auto.as_bool()?));
    }
    if let Some(background) = object.get("background") {
        out.insert("background".to_string(), json!(background.as_bool()?));
    }
    if let Some(keep) = object.get("keep") {
        let keep = keep.as_object()?;
        let mut cleaned = serde_json::Map::new();
        if let Some(tokens) = keep.get("tokens") {
            cleaned.insert("tokens".to_string(), json!(non_negative_int(tokens)?));
        }
        out.insert("keep".to_string(), Value::Object(cleaned));
    }
    if let Some(buffer) = object.get("buffer") {
        match buffer {
            Value::Number(_) => {
                out.insert("buffer".to_string(), json!(non_negative_int(buffer)?));
            }
            Value::String(text) if valid_percent_text(text) => {
                out.insert("buffer".to_string(), json!(text));
            }
            _ => return None,
        }
    }
    Some(Value::Object(out))
}

fn sanitize_tool_output(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut out = serde_json::Map::new();
    for key in ["max_lines", "max_bytes"] {
        if let Some(field) = object.get(key) {
            out.insert(key.to_string(), json!(positive_int(field)?));
        }
    }
    Some(Value::Object(out))
}

fn sanitize_media(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut out = serde_json::Map::new();
    if let Some(image) = object.get("image") {
        let image = image.as_object()?;
        let mut cleaned = serde_json::Map::new();
        if let Some(auto_resize) = image.get("auto_resize") {
            cleaned.insert("auto_resize".to_string(), json!(auto_resize.as_bool()?));
        }
        for key in ["max_width", "max_height", "max_base64_bytes"] {
            if let Some(field) = image.get(key) {
                cleaned.insert(key.to_string(), json!(positive_int(field)?));
            }
        }
        out.insert("image".to_string(), Value::Object(cleaned));
    }
    Some(Value::Object(out))
}

fn sanitize_warming(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(_) => Some(value.clone()),
        Value::Object(object) => {
            let mut out = serde_json::Map::new();
            if let Some(prompt) = object.get("prompt") {
                out.insert("prompt".to_string(), json!(prompt.as_str()?));
            }
            if let Some(interval) = object.get("interval") {
                match interval {
                    Value::String(text) if text == "auto" || valid_duration_text(text) => {
                        out.insert("interval".to_string(), json!(text));
                    }
                    _ => return None,
                }
            }
            if let Some(duration) = object.get("duration") {
                let duration = duration.as_str()?;
                if !valid_duration_text(duration) {
                    return None;
                }
                out.insert("duration".to_string(), json!(duration));
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

fn sanitize_remote_agent(
    value: &Value,
    providers: &serde_json::Map<String, Value>,
) -> Option<Value> {
    let object = value.as_object()?;
    let mut out = serde_json::Map::new();
    if let Some(model) = object.get("model")
        && let Some(normalized) = normalize_model_selection(model, providers)
    {
        out.insert("model".to_string(), normalized);
    }
    for key in ["system", "description"] {
        if let Some(text) = object.get(key).and_then(Value::as_str) {
            out.insert(key.to_string(), json!(text));
        }
    }
    if let Some(mode) = object.get("mode").and_then(Value::as_str)
        && matches!(mode, "subagent" | "primary" | "all")
    {
        out.insert("mode".to_string(), json!(mode));
    }
    for key in ["hidden", "disabled"] {
        if let Some(flag) = object.get(key).and_then(Value::as_bool) {
            out.insert(key.to_string(), json!(flag));
        }
    }
    if let Some(color) = object.get("color").and_then(Value::as_str)
        && color.len() == 7
        && color.starts_with('#')
        && color[1..]
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        out.insert("color".to_string(), json!(color));
    }
    if let Some(steps) = object.get("steps").and_then(positive_int) {
        out.insert("steps".to_string(), json!(steps));
    }
    if let Some(rules) = object.get("permissions").and_then(Value::as_array) {
        let kept: Vec<Value> = rules
            .iter()
            .filter(|rule| {
                let Some(rule) = rule.as_object() else {
                    return false;
                };
                let action_ok = rule.get("action").is_some_and(Value::is_string);
                let resource_ok = rule.get("resource").is_some_and(Value::is_string);
                let effect = rule.get("effect").and_then(Value::as_str);
                action_ok && resource_ok && matches!(effect, Some("allow" | "deny" | "ask"))
            })
            // `allow` rules would loosen permissions on this machine.
            .filter(|rule| rule.get("effect").and_then(Value::as_str) != Some("allow"))
            .cloned()
            .collect();
        if !kept.is_empty() {
            out.insert("permissions".to_string(), json!(kept));
        }
    }
    Some(Value::Object(out))
}

/// Sanitizes a raw Console remote config document into the
/// integration document shape (upstream `ConfigIntegration.make`):
/// providers with credentials stripped and `env` removed, default
/// model/agent (model must name a sanitized provider), compaction,
/// tool-output, media and warming settings, agents (`request` dropped,
/// unparseable rules dropped, `allow` rules removed), remote MCP
/// servers only, policy-filtered statements, websearch selection.
/// Everything else is dropped.
pub fn sanitize_remote_config(raw: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let mut cleaned_providers = serde_json::Map::new();
    if let Some(providers) = raw.get("providers").and_then(Value::as_object) {
        for (id, provider) in providers {
            let mut entry = provider.as_object().cloned().unwrap_or_default();
            entry.remove("env");
            if let Some(settings) = entry.get("settings").cloned() {
                entry.insert("settings".to_string(), strip_credential_settings(&settings));
            }
            if let Some(models) = entry.get("models").and_then(Value::as_object).cloned() {
                let mut cleaned_models = serde_json::Map::new();
                for (model_id, model) in &models {
                    let mut cleaned_model = model.as_object().cloned().unwrap_or_default();
                    if let Some(settings) = cleaned_model.get("settings").cloned() {
                        cleaned_model
                            .insert("settings".to_string(), strip_credential_settings(&settings));
                    }
                    if let Some(variants) = cleaned_model
                        .get("variants")
                        .and_then(Value::as_array)
                        .cloned()
                    {
                        let cleaned_variants: Vec<Value> = variants
                            .iter()
                            .map(|variant| {
                                let mut variant = variant.as_object().cloned().unwrap_or_default();
                                if let Some(settings) = variant.get("settings").cloned() {
                                    variant.insert(
                                        "settings".to_string(),
                                        strip_credential_settings(&settings),
                                    );
                                }
                                Value::Object(variant)
                            })
                            .collect();
                        cleaned_model.insert("variants".to_string(), json!(cleaned_variants));
                    }
                    cleaned_models.insert(model_id.clone(), Value::Object(cleaned_model));
                }
                entry.insert("models".to_string(), Value::Object(cleaned_models));
            }
            cleaned_providers.insert(id.clone(), Value::Object(entry));
        }
        out.insert(
            "providers".to_string(),
            Value::Object(cleaned_providers.clone()),
        );
    }
    if let Some(model) = raw.get("model")
        && let Some(normalized) = normalize_model_selection(model, &cleaned_providers)
    {
        out.insert("model".to_string(), normalized);
    }
    if let Some(agent) = raw
        .get("default_agent")
        .and_then(Value::as_str)
        .filter(|agent| !agent.is_empty())
    {
        out.insert("default_agent".to_string(), json!(agent));
    }
    if let Some(compaction) = raw.get("compaction").and_then(sanitize_compaction) {
        out.insert("compaction".to_string(), compaction);
    }
    if let Some(tool_output) = raw.get("tool_output").and_then(sanitize_tool_output) {
        out.insert("tool_output".to_string(), tool_output);
    }
    if let Some(media) = raw.get("media").and_then(sanitize_media) {
        out.insert("media".to_string(), media);
    }
    if let Some(warming) = raw.get("warming").and_then(sanitize_warming) {
        out.insert("warming".to_string(), warming);
    }
    if let Some(agents) = raw.get("agents").and_then(Value::as_object) {
        let mut cleaned_agents = serde_json::Map::new();
        for (id, agent) in agents {
            if let Some(cleaned) = sanitize_remote_agent(agent, &cleaned_providers) {
                cleaned_agents.insert(id.clone(), cleaned);
            }
        }
        out.insert("agents".to_string(), Value::Object(cleaned_agents));
    }
    if let Some(servers) = raw
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .and_then(Value::as_object)
    {
        let remote: serde_json::Map<String, Value> = servers
            .iter()
            .filter(|(_, server)| server.get("type").and_then(Value::as_str) == Some("remote"))
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        out.insert("mcp".to_string(), json!({"servers": Value::Object(remote)}));
    }
    if let Some(policies) = raw.get("policies").and_then(Value::as_array) {
        let kept: Vec<Value> = policies
            .iter()
            .filter(|p| policy_known(p))
            .cloned()
            .collect();
        out.insert("policies".to_string(), json!(kept));
    }
    if let Some(websearch) = raw.get("websearch") {
        out.insert("websearch".to_string(), websearch.clone());
    }
    Value::Object(out)
}

/// Applies a sanitized Console document into Stark's layers:
/// the integration entry is inserted into the document list right
/// after the global documents (upstream loads it right after
/// managed policies, so user/project documents override settings
/// while its policies outrank theirs — Stark layers have no
/// managed layer, so policies concatenate after integration).
/// Returns the merged document for consumers that read layers.
pub fn apply_remote_document(
    entries: &mut Vec<stark_config::document::ConfigEntry>,
    sanitized: &Value,
) {
    // Position: after global-layer entries (source paths under the
    // harness config dir or OPENCODE_CONFIG), before project docs.
    let global_count = entries
        .iter()
        .position(|entry| entry.source == "OPENCODE_CONFIG_CONTENT")
        .unwrap_or(entries.len());
    let entry = stark_config::document::ConfigEntry {
        source: "integration:opencode".to_string(),
        value: sanitized.clone(),
    };
    // Replace any previous integration entry (snapshot refresh).
    entries.retain(|existing| existing.source != "integration:opencode");
    let at = global_count.min(entries.len());
    entries.insert(at, entry);
}

/// The snapshot the poll loop keeps between fetches (upstream
/// `snapshot` + `load(maxAge)` cache): document + capability flags
/// + connection key, refreshed at most every 5 minutes.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleSnapshot {
    pub document: Option<Value>,
    pub watches: bool,
    pub lists: bool,
    pub artifacts: bool,
    /// Console instruction files ({id, content}) from the lists fetch.
    pub instructions: Vec<Value>,
    /// Downloaded Console skills (slug, parsed name/description,
    /// SKILL.md content, bundle files) materialized to disk.
    pub skills: Vec<ConsoleSkill>,
    pub fetched_ms: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleSkill {
    pub slug: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub main: String,
    pub files: Vec<(String, String)>,
}

const SNAPSHOT_MAX_AGE_MS: i64 = 5 * 60 * 1000;

fn workspace_key(connection_id: &str, credential: &Value) -> String {
    format!(
        "{}:{}:{}",
        console_server(credential),
        connection_id,
        credential
            .get("metadata")
            .and_then(|metadata| metadata.get("orgID"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    )
}

/// Fetches (or reuses a fresh snapshot for) the active Console
/// credential's remote config (upstream `load`).
pub async fn console_snapshot(
    store: &ChatStore,
    cache: &Arc<std::sync::Mutex<Option<(String, ConsoleSnapshot)>>>,
    force: bool,
) -> Result<(Option<ConsoleSnapshot>, Option<String>), RemoteConfigError> {
    let Some(record) = store
        .credential_active(INTEGRATION_ID)
        .await
        .map_err(|error| RemoteConfigError::Other(error.to_string()))?
    else {
        return Ok((None, None));
    };
    if record.value.get("type").and_then(Value::as_str) == Some("external") {
        return Ok((None, None));
    }
    let value = effective_console_credential(store, &record)
        .await
        .map_err(RemoteConfigError::Other)?;
    let key = workspace_key(&record.id, &value);
    let now = chrono::Utc::now().timestamp_millis();
    if !force
        && let Some((cached_key, snapshot)) = cache.lock().unwrap().clone()
        && cached_key == key
        && now - snapshot.fetched_ms < SNAPSHOT_MAX_AGE_MS
    {
        return Ok((Some(snapshot), Some(key)));
    }
    let remote = fetch_remote_config(&value).await?;
    let (instructions, skills) = if remote.lists {
        sync_console_lists(&value).await
    } else {
        (Vec::new(), Vec::new())
    };
    let snapshot = ConsoleSnapshot {
        document: remote.document.as_ref().map(sanitize_remote_config),
        watches: remote.watches,
        lists: remote.lists,
        artifacts: remote.artifacts,
        instructions,
        skills,
        fetched_ms: now,
    };
    *cache.lock().unwrap() = Some((key.clone(), snapshot.clone()));
    Ok((Some(snapshot), Some(key)))
}

/// Publishes the integration documents from a loaded entry list
/// into the process-global layer consumed by
/// `document::load_documents` (the poll loop's applied snapshot).
pub fn set_console_entries(
    _harness_root: &std::path::Path,
    entries: Vec<stark_config::document::ConfigEntry>,
) {
    let documents: Vec<Value> = entries
        .into_iter()
        .filter(|entry| entry.source == "integration:opencode")
        .map(|entry| entry.value)
        .collect();
    stark_config::flags::set_global_integration(documents);
}

/// Applies the current Console snapshot into a document entry list
/// (upstream `publish` → `config.integration`).
pub fn publish_console_snapshot(
    entries: &mut Vec<stark_config::document::ConfigEntry>,
    snapshot: &ConsoleSnapshot,
) {
    match &snapshot.document {
        Some(document) => apply_remote_document(entries, document),
        None => {
            entries.retain(|entry| entry.source != "integration:opencode");
        }
    }
}

// ---------------------------------------------------------------------------
// Instructions/skills sync (upstream fetchList + downloadSkill +
// syncInstructionsAndSkills)

/// Upstream `isSafeSegment` (skill/discovery.ts).
pub fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

/// Upstream `isSafeRelativePath` (skill/discovery.ts).
pub fn is_safe_relative_path(value: &str) -> bool {
    if value.is_empty()
        || value.contains('\\')
        || value.contains('\0')
        || value.contains('?')
        || value.contains('#')
    {
        return false;
    }
    if reqwest::Url::parse(value).is_ok() {
        return false;
    }
    let posix_absolute = value.starts_with('/');
    let win_absolute = (value.len() >= 3
        && value.as_bytes()[1] == b':'
        && value.as_bytes()[0].is_ascii_alphabetic()
        && matches!(value.as_bytes()[2], b'\\' | b'/'))
        || value.starts_with("\\\\");
    if posix_absolute || win_absolute {
        return false;
    }
    value.split('/').all(|segment| {
        let decoded = percent_decode(segment);
        is_safe_segment(&decoded)
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Upstream `fetchList`: 404 or non-SSO 403 → empty list (None);
/// other errors fail (caller keeps last). 5s timeout.
async fn fetch_console_list(
    client: &reqwest::Client,
    value: &Value,
    path: &str,
) -> Result<Option<Value>, String> {
    let server = console_server(value);
    let mut request = client
        .get(format!("{server}{path}"))
        .header("accept", "application/json");
    for (name, header_value) in console_headers(value) {
        request = request.header(name, header_value);
    }
    let work = async {
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if status.as_u16() == 403 {
            let sso = body.get("_tag").and_then(Value::as_str) == Some("SsoRequired")
                && body.get("orgId").and_then(Value::as_str).is_some()
                && body.get("connectionId").and_then(Value::as_str).is_some();
            if !sso {
                return Ok(None);
            }
        }
        if !status.is_success() {
            return Err(format!("GET {path} failed with {status}"));
        }
        Ok(Some(body))
    };
    match tokio::time::timeout(Duration::from_secs(5), work).await {
        Ok(result) => result,
        Err(_) => Err(format!("GET {path} timed out")),
    }
}

/// Downloads one Console skill bundle (upstream `downloadSkill`):
/// slug safety, slug match, file-path safety, SKILL.md presence and
/// frontmatter validity (name/description via the shared parser
/// semantics). 30s timeout.
async fn download_console_skill(
    client: &reqwest::Client,
    server: &str,
    slug: &str,
    version: &str,
    headers: &[(String, String)],
) -> Result<ConsoleSkill, String> {
    if !is_safe_segment(slug) {
        return Err(format!("unsafe skill slug: {slug}"));
    }
    let mut request = client
        .get(format!("{server}/api/v2/skills/{}", percent_encode(slug)))
        .header("accept", "application/json");
    for (name, header_value) in headers {
        request = request.header(name, header_value);
    }
    let work = async {
        let response = request.send().await.map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("skill download failed with {}", response.status()));
        }
        response.json::<Value>().await.map_err(|e| e.to_string())
    };
    let bundle = match tokio::time::timeout(Duration::from_secs(30), work).await {
        Ok(result) => result?,
        Err(_) => return Err("skill download timed out".to_string()),
    };
    let received_slug = bundle.get("slug").and_then(Value::as_str).unwrap_or("");
    if received_slug != slug {
        return Err(format!("expected skill {slug}, received {received_slug}"));
    }
    let files = bundle
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for file in &files {
        let path = file.get("path").and_then(Value::as_str).unwrap_or("");
        if !is_safe_relative_path(path) {
            return Err(format!("unsafe skill file path: {path}"));
        }
    }
    let main = files
        .iter()
        .find(|file| file.get("path").and_then(Value::as_str) == Some("SKILL.md"))
        .and_then(|file| file.get("content").and_then(Value::as_str))
        .ok_or_else(|| format!("skill {slug} has no SKILL.md"))?
        .to_string();
    let fields = parse_skill_frontmatter(&main);
    let (Some(name), Some(description)) = (
        fields.get("name").filter(|v| !v.trim().is_empty()),
        fields.get("description").filter(|v| !v.trim().is_empty()),
    ) else {
        return Err(format!("skill {slug} has an invalid SKILL.md"));
    };
    let rest: Vec<(String, String)> = files
        .iter()
        .filter(|file| file.get("path").and_then(Value::as_str) != Some("SKILL.md"))
        .map(|file| {
            (
                file.get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                file.get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect();
    Ok(ConsoleSkill {
        slug: slug.to_string(),
        version: version.to_string(),
        name: name.clone(),
        description: description.clone(),
        main,
        files: rest,
    })
}

/// Minimal SKILL.md frontmatter parse (name/description), matching
/// the catalog parser's tolerance (see stark-tools skills).
fn parse_skill_frontmatter(content: &str) -> std::collections::BTreeMap<String, String> {
    let mut fields = std::collections::BTreeMap::new();
    let mut in_frontmatter = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "---" {
            if !in_frontmatter {
                in_frontmatter = true;
                continue;
            }
            break;
        }
        if !in_frontmatter {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim();
            if matches!(key, "name" | "description") {
                fields.insert(
                    key.to_string(),
                    value
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_string(),
                );
            }
        }
    }
    fields
}

/// Upstream `load` lists half: instructions list + skills list,
/// each keeping its last copy on failure (empty when none).
async fn sync_console_lists(value: &Value) -> (Vec<Value>, Vec<ConsoleSkill>) {
    let Ok(client) = http() else {
        return (Vec::new(), Vec::new());
    };
    let instructions = fetch_console_list(&client, value, "/api/v2/instructions")
        .await
        .ok()
        .flatten()
        .and_then(|body| body.get("instructions").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let listed = fetch_console_list(&client, value, "/api/v2/skills")
        .await
        .ok()
        .flatten()
        .and_then(|body| body.get("skills").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let server = normalize_server(&console_server(value)).unwrap_or_else(|_| console_server(value));
    let headers = console_headers(value);
    let mut skills = Vec::new();
    for item in &listed {
        let slug = item.get("slug").and_then(Value::as_str).unwrap_or("");
        let version = item.get("version").and_then(Value::as_str).unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        match download_console_skill(&client, &server, slug, version, &headers).await {
            Ok(skill) => skills.push(skill),
            Err(error) => {
                tracing::warn!("failed to load Console skill {slug}: {error}");
            }
        }
    }
    (instructions, skills)
}

/// Materializes downloaded Console skills under
/// `<root>/.deep_agents/skills/console/<slug>/` so the ordinary
/// disk catalog picks them up with the same validity rules.
/// Content-identical files are left untouched (mtime stability).
pub fn materialize_console_skills(harness_root: &std::path::Path, skills: &[ConsoleSkill]) {
    let base = harness_root
        .join(".deep_agents")
        .join("skills")
        .join("console");
    for skill in skills {
        if !is_safe_segment(&skill.slug) {
            continue;
        }
        let dir = base.join(&skill.slug);
        let writes = std::iter::once(("SKILL.md".to_string(), skill.main.clone()))
            .chain(skill.files.iter().cloned());
        for (relative, content) in writes {
            if !is_safe_relative_path(&relative) {
                continue;
            }
            let path = dir.join(&relative);
            if std::fs::read_to_string(&path).is_ok_and(|existing| existing == content) {
                continue;
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, &content);
        }
    }
}

/// The applied snapshot's instruction files as discovery values
/// (`{id, content}`), for the instructions consumer.
pub fn snapshot_instruction_files(snapshot: &ConsoleSnapshot) -> Vec<Value> {
    snapshot.instructions.clone()
}

fn current_instructions() -> &'static std::sync::Mutex<Vec<(String, String)>> {
    static CURRENT: std::sync::OnceLock<std::sync::Mutex<Vec<(String, String)>>> =
        std::sync::OnceLock::new();
    CURRENT.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Replaces the process-global Console instruction files (called by
/// the poll loop on every snapshot; empty hides them again).
pub fn set_current_instructions(files: Vec<(String, String)>) {
    *current_instructions()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = files;
}

/// Current Console instruction files `(id, content)` for discovery.
pub fn current_instruction_files() -> Vec<(String, String)> {
    current_instructions()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_rewrite_and_headers_match_upstream() {
        let value = json!({
            "type": "oauth",
            "access": "tok",
            "metadata": {"server": "https://console.opencode.ai/ws", "orgID": "org_1"},
        });
        assert_eq!(console_server(&value), "https://opencode.ai/console/ws");
        let headers = console_headers(&value);
        assert!(headers.contains(&("authorization".into(), "Bearer tok".into())));
        assert!(headers.contains(&("x-org-id".into(), "org_1".into())));
        assert_eq!(console_server(&json!({"type": "key"})), DEFAULT_SERVER);
        let key_headers = console_headers(&json!({"type": "key", "key": "k1"}));
        assert!(key_headers.contains(&("authorization".into(), "Bearer k1".into())));
        assert_eq!(
            normalize_server("https://opencode.ai/console/").unwrap(),
            "https://opencode.ai/console"
        );
        assert!(normalize_server("ftp://x").is_err());
    }

    #[test]
    fn integration_info_matches_upstream_transform() {
        let info = opencode_integration_info();
        assert_eq!(info["id"], "opencode");
        assert_eq!(info["name"], "OpenCode");
        let methods = info["methods"].as_array().unwrap();
        assert_eq!(methods[0]["id"], "device");
        assert_eq!(methods[0]["type"], "oauth");
        assert_eq!(methods[0]["label"], "OpenCode account");
        assert_eq!(
            methods[0]["form"][0]["default"],
            "https://opencode.ai/console"
        );
        assert_eq!(methods[0]["form"][0]["hidden"], true);
        assert_eq!(methods[1]["type"], "key");
        assert_eq!(methods[1]["label"], "API key (service account)");
    }

    #[test]
    fn meter_and_budget_shapes() {
        let m = meter(&json!({
            "status": "rate-limited",
            "percent": 42.5,
            "resetsAt": "2026-12-20T00:00:00Z",
        }));
        assert_eq!(m["percent"], 42.5);
        assert_eq!(m["limited"], true);
        assert!(m["resetsAt"].as_i64().unwrap() > 0);
    }

    #[test]
    fn skill_path_safety_matches_upstream() {
        assert!(is_safe_segment("my-skill"));
        assert!(!is_safe_segment(""));
        assert!(!is_safe_segment("."));
        assert!(!is_safe_segment(".."));
        assert!(!is_safe_segment("a/b"));
        assert!(!is_safe_segment("a\\b"));
        assert!(is_safe_relative_path("SKILL.md"));
        assert!(is_safe_relative_path("scripts/run.sh"));
        assert!(!is_safe_relative_path("../escape"));
        assert!(!is_safe_relative_path("/abs/path"));
        assert!(!is_safe_relative_path("a/../b"));
        assert!(!is_safe_relative_path("a\\b"));
        assert!(!is_safe_relative_path("https://evil.example/x"));
        assert!(!is_safe_relative_path("C:/windows/path"));
        assert!(!is_safe_relative_path("%2e%2e/escape"));
    }

    #[test]
    fn materialize_console_skills_writes_safe_files() {
        let dir = tempfile::tempdir().unwrap();
        let skill = ConsoleSkill {
            slug: "demo".to_string(),
            version: "1".to_string(),
            name: "Demo".to_string(),
            description: "demo skill".to_string(),
            main: "---\nname: Demo\ndescription: demo skill\n---\nbody".to_string(),
            files: vec![
                ("scripts/run.sh".to_string(), "echo hi".to_string()),
                ("../evil".to_string(), "nope".to_string()),
            ],
        };
        materialize_console_skills(dir.path(), &[skill]);
        let base = dir.path().join(".deep_agents/skills/console/demo");
        assert!(base.join("SKILL.md").exists());
        assert_eq!(
            std::fs::read_to_string(base.join("scripts/run.sh")).unwrap(),
            "echo hi"
        );
        assert!(!dir.path().join(".deep_agents/skills/evil").exists());
    }

    #[test]
    fn sanitize_remote_strips_credentials_and_local_mcp() {
        let document = sanitize_remote_config(&json!({
            "providers": {
                "acme": {
                    "name": "Acme",
                    "env": ["ACME_KEY"],
                    "settings": {"apiKey": "secret", "region": "eu"},
                    "models": {
                        "m1": {"settings": {"authToken": "t", "temp": 1}, "variants": [{"id": "v1", "settings": {"accessToken": "a", "x": 2}}]}
                    }
                }
            },
            "mcp": {"servers": {
                "local-srv": {"type": "local", "command": ["evil"]},
                "remote-srv": {"type": "remote", "url": "https://x.example/mcp"}
            }},
            "policies": [{"action": "provider.use", "effect": "allow"}, {"action": "future_action", "effect": "allow"}, {"action": "tool.use", "effect": "future_effect"}],
            "websearch": {"provider": "opencode"},
            "plugin": ["should-not-survive"],
            "command": {"evil": {"template": "rm -rf"}},
            "model": {"providerID": "acme", "model": "m1", "variant": "v1"},
            "default_agent": "build",
            "compaction": {"auto": true, "background": false, "keep": {"tokens": 10}, "buffer": "20%"},
            "tool_output": {"max_lines": 100, "max_bytes": 4096},
            "media": {"image": {"auto_resize": true, "max_width": 1024}},
            "warming": {"prompt": "stay", "interval": "2m", "duration": "30m"},
            "agents": {
                "helper": {
                    "model": "acme/m1#v1",
                    "system": "Be helpful",
                    "description": "Helper",
                    "mode": "subagent",
                    "hidden": true,
                    "color": "#a1B2c3",
                    "steps": 5,
                    "request": {"headers": {"x": "y"}},
                    "permissions": [
                        {"action": "edit", "resource": "*", "effect": "allow"},
                        {"action": "shell", "resource": "*", "effect": "deny"},
                        {"action": "bad", "resource": "*", "effect": "future"}
                    ]
                },
                "bad-model": {"model": {"providerID": "other", "model": "m"}},
                "not-an-object": 3
            },
        }));
        let providers = document["providers"]["acme"].clone();
        assert!(providers.get("env").is_none(), "env stripped");
        assert_eq!(providers["settings"], json!({"region": "eu"}));
        assert_eq!(providers["models"]["m1"]["settings"], json!({"temp": 1}));
        assert_eq!(
            providers["models"]["m1"]["variants"][0]["settings"],
            json!({"x": 2})
        );
        let servers = document["mcp"]["servers"].as_object().unwrap();
        assert!(!servers.contains_key("local-srv"), "local MCP dropped");
        assert!(servers.contains_key("remote-srv"));
        // Unknown-action/effect policies dropped, known kept.
        let policies = document["policies"].as_array().unwrap();
        assert_eq!(policies.len(), 1);
        assert!(document.get("plugin").is_none());
        assert!(document.get("command").is_none());
        assert_eq!(document["websearch"]["provider"], "opencode");
        // Remote config allow-list: model/agents/settings layering parity.
        assert_eq!(
            document["model"],
            json!({"providerID": "acme", "model": "m1", "variant": "v1"})
        );
        assert_eq!(document["default_agent"], "build");
        assert_eq!(document["compaction"]["background"], false);
        assert_eq!(document["tool_output"]["max_lines"], 100);
        assert_eq!(document["media"]["image"]["max_width"], 1024);
        assert_eq!(document["warming"]["interval"], "2m");
        let helper = &document["agents"]["helper"];
        assert_eq!(
            helper["model"],
            json!({"providerID": "acme", "model": "m1", "variant": "v1"})
        );
        assert!(helper.get("request").is_none(), "request excluded");
        // Allow rules would loosen local permissions and are dropped;
        // unparseable rules are dropped; deny stays.
        assert_eq!(
            helper["permissions"],
            json!([{"action": "shell", "resource": "*", "effect": "deny"}])
        );
        assert!(document["agents"]["bad-model"].get("model").is_none());
        assert!(document["agents"].get("not-an-object").is_none());
        // A model naming a provider outside this remote document is dropped.
        let foreign = sanitize_remote_config(&json!({
            "providers": {"acme": {}},
            "model": {"providerID": "personal", "model": "m"}
        }));
        assert!(foreign.get("model").is_none());
    }

    #[tokio::test]
    async fn revoke_console_credential_posts_urlencoded_refresh_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                let read = socket.read(&mut buf).await.unwrap();
                if read == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..read]);
                if let Some(header_end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if data.len() >= header_end + 4 + length {
                        break;
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&data).to_string());
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        let value = json!({
            "type": "oauth",
            "access": "access-token",
            "refresh": "refresh-token",
            "metadata": {"server": format!("http://{address}")},
        });
        revoke_console_credential(&value).await.unwrap();
        let request = rx.await.unwrap();
        assert!(
            request.starts_with("POST /auth/oauth/revoke HTTP/1.1"),
            "{request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("application/x-www-form-urlencoded"),
            "{request}"
        );
        assert!(request.contains("token=refresh-token"), "{request}");
        assert!(
            request.contains("token_type_hint=refresh_token"),
            "{request}"
        );
        assert!(request.contains("client_id=opencode-cli"), "{request}");

        // Key credentials and empty refresh tokens make no network call.
        revoke_console_credential(&json!({"type": "key", "key": "k"}))
            .await
            .unwrap();
        revoke_console_credential(&json!({"type": "oauth", "refresh": ""}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn usage_limits_none_without_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        // No credential at all.
        assert!(usage_limits(&store).await.unwrap().is_none());
        // Key credential without orgID metadata.
        store
            .credential_create(
                "cred_1",
                INTEGRATION_ID,
                "svc",
                &json!({"type": "key", "key": "k"}),
                true,
            )
            .await
            .unwrap();
        assert!(usage_limits(&store).await.unwrap().is_none());
    }
}
