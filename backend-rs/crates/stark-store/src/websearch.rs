//! Web search provider registry + Console hosted search — ports of
//! upstream `packages/core/src/websearch.ts` (selection, cooldowns,
//! failover) and the Console provider in
//! `packages/core/src/plugin/provider/opencode.ts` (`search`).
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/websearch.ts): providers are registered
//! compiled-in (only the Console hosted provider exists today);
//! selection persists in plugin_kv (`websearch:provider`); the
//! consent form rides the broker question surface with the same
//! fields/texts. The 429/402/432 quota failover applies when more
//! than one provider is registered.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::console_access;
use crate::{ChatStore, CredentialRecord};

pub const PROVIDER_KEY: &str = "websearch:provider";
pub const PERPLEXITY_INTEGRATION_ID: &str = "perplexity";
pub const PERPLEXITY_ENV: &str = "PERPLEXITY_API_KEY";
const QUOTA_COOLDOWN_MS: i64 = 15 * 60_000;

/// Whether a non-empty Perplexity key currently exists (active key
/// credential or env), mirroring upstream provider-plugin `state.listed`.
static PERPLEXITY_LISTED: AtomicBool = AtomicBool::new(false);

fn perplexity_env_key() -> Option<String> {
    std::env::var(PERPLEXITY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn perplexity_listed() -> bool {
    PERPLEXITY_LISTED.load(Ordering::Relaxed) || perplexity_env_key().is_some()
}

fn provider_listed(id: &str) -> bool {
    id != PERPLEXITY_INTEGRATION_ID || perplexity_listed()
}

/// Whether a Perplexity API key is currently available (env or active key
/// credential).
pub async fn has_perplexity_key(store: &ChatStore) -> bool {
    if perplexity_env_key().is_some() {
        return true;
    }
    store
        .credential_active(PERPLEXITY_INTEGRATION_ID)
        .await
        .ok()
        .flatten()
        .is_some_and(|record| credential_is_key(&record.value))
}

/// Recomputes the Perplexity listing state; call at startup and after
/// credential mutations.
pub async fn refresh_perplexity_listing(store: &ChatStore) {
    PERPLEXITY_LISTED.store(has_perplexity_key(store).await, Ordering::Relaxed);
}

fn credential_is_key(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("key")
        && value
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.is_empty())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone)]
pub struct WebSearchError {
    pub message: String,
    pub provider_id: Option<String>,
    /// HTTP status when the failure came from an HTTP response
    /// (drives tool error text + failover decisions).
    pub status: Option<u16>,
    /// Retry-After header for 429 cooldowns.
    pub retry_after: Option<String>,
    /// MCP-shaped tool error (quota failover without HTTP).
    pub tool_error: bool,
}

impl std::fmt::Display for WebSearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for WebSearchError {}

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub url: String,
    pub title: Option<String>,
    pub content: Option<String>,
    pub published: Option<i64>,
}

impl SearchResult {
    pub fn json(&self) -> Value {
        let mut out = json!({"url": self.url});
        if let Some(title) = &self.title {
            out["title"] = json!(title);
        }
        if let Some(content) = &self.content {
            out["content"] = json!(content);
        }
        if let Some(published) = self.published {
            out["time"] = json!({"published": published});
        }
        out
    }
}

pub type SearchFn = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<SearchResult>, WebSearchError>> + Send>,
        > + Send
        + Sync,
>;

struct Registry {
    providers: BTreeMap<String, (String, SearchFn)>,
    cooldowns: HashMap<String, (i64, WebSearchError)>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            providers: BTreeMap::new(),
            cooldowns: HashMap::new(),
        })
    })
}

/// Registers a search provider (upstream `editor.add`).
pub fn register_provider(id: &str, name: &str, search: SearchFn) {
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .providers
        .insert(id.to_string(), (name.to_string(), search));
}

/// Registered providers sorted by name (upstream `providers()`).
pub fn providers() -> Vec<Value> {
    let mut listed: Vec<(String, String)> = registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .providers
        .iter()
        .map(|(id, (name, _))| (id.clone(), name.clone()))
        .collect();
    listed.sort_by(|a, b| a.1.cmp(&b.1));
    listed
        .into_iter()
        .filter(|(id, _)| provider_listed(id))
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect()
}

/// Whether any provider is registered and selection isn't disabled.
pub async fn available(store: &ChatStore) -> bool {
    refresh_perplexity_listing(store).await;
    let has_listed = registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .providers
        .keys()
        .any(|id| provider_listed(id));
    if !has_listed {
        return false;
    }
    selection(store).await != Some(Selection::Disabled)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    Provider(String),
    Random,
    Disabled,
    Unset,
}

pub async fn selection(store: &ChatStore) -> Option<Selection> {
    let stored = store
        .plugin_kv_get("opencode.websearch", PROVIDER_KEY)
        .await
        .ok()
        .flatten()?;
    match stored {
        Value::Bool(false) => Some(Selection::Disabled),
        Value::String(text) if text == "random" => Some(Selection::Random),
        Value::String(text) if !text.is_empty() => {
            let known = registry()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .providers
                .contains_key(&text);
            if known {
                Some(Selection::Provider(text))
            } else {
                // Upstream drops undecodable selections; unknown ids
                // fall through to unset (stored removal next write).
                let _ = store
                    .plugin_kv_remove("opencode.websearch", PROVIDER_KEY)
                    .await;
                Some(Selection::Unset)
            }
        }
        _ => {
            let _ = store
                .plugin_kv_remove("opencode.websearch", PROVIDER_KEY)
                .await;
            Some(Selection::Unset)
        }
    }
}

pub async fn select(store: &ChatStore, selection: &Selection) -> Result<(), String> {
    let value = match selection {
        Selection::Provider(id) => json!(id),
        Selection::Random => json!("random"),
        Selection::Disabled => json!(false),
        Selection::Unset => Value::Null,
    };
    if matches!(selection, Selection::Unset) {
        store
            .plugin_kv_remove("opencode.websearch", PROVIDER_KEY)
            .await
    } else {
        store
            .plugin_kv_set("opencode.websearch", PROVIDER_KEY, &value)
            .await
    }
    .map_err(|error| error.to_string())
}

fn cooldown_millis(retry_after: Option<&str>, now: i64) -> i64 {
    let Some(value) = retry_after.map(str::trim).filter(|v| !v.is_empty()) else {
        return 60_000;
    };
    if let Ok(seconds) = value.parse::<f64>() {
        return if seconds >= 0.0 {
            (seconds * 1000.0) as i64
        } else {
            60_000
        };
    }
    match chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .or_else(|| chrono::DateTime::parse_from_rfc3339(value).ok())
    {
        Some(date) => (date.timestamp_millis() - now).max(0),
        None => 60_000,
    }
}

fn failover_until(error: &WebSearchError, now: i64) -> Option<i64> {
    if error.tool_error {
        return Some(now + QUOTA_COOLDOWN_MS);
    }
    match error.status {
        Some(429) => Some(now + cooldown_millis(error.retry_after.as_deref(), now)),
        Some(402) | Some(432) => Some(now + QUOTA_COOLDOWN_MS),
        _ => None,
    }
}

/// Session affinity for random selection (upstream `preferred`).
fn affinity() -> &'static Mutex<HashMap<Option<String>, Option<String>>> {
    static AFFINITY: OnceLock<Mutex<HashMap<Option<String>, Option<String>>>> = OnceLock::new();
    AFFINITY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn random_provider(
    session_id: Option<&str>,
    attempted: &std::collections::HashSet<String>,
) -> Option<(String, String, SearchFn)> {
    let now = now_ms();
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    let known: std::collections::HashSet<String> = guard.providers.keys().cloned().collect();
    guard
        .cooldowns
        .retain(|id, (until, _)| *until > now && known.contains(id));
    let preferred = affinity()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&session_id.map(str::to_string))
        .cloned()
        .flatten();
    if let Some(id) = &preferred
        && let Some((name, search)) = guard.providers.get(id)
        && !guard.cooldowns.contains_key(id)
        && !attempted.contains(id)
    {
        return Some((id.clone(), name.clone(), search.clone()));
    }
    let available: Vec<(String, String, SearchFn)> = guard
        .providers
        .iter()
        .filter(|(id, _)| !guard.cooldowns.contains_key(*id) && !attempted.contains(*id))
        .filter(|(id, _)| provider_listed(id))
        .map(|(id, (name, search))| (id.clone(), name.clone(), search.clone()))
        .collect();
    if available.is_empty() {
        return None;
    }
    // Pseudo-random pick by time (upstream Math.random; session
    // affinity above keeps it stable once chosen).
    let index = (now as usize ^ std::process::id() as usize) % available.len();
    let chosen = available[index].clone();
    affinity()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session_id.map(str::to_string), Some(chosen.0.clone()));
    Some(chosen)
}

/// Query entry (upstream `WebSearch.query`): explicit provider →
/// selection → default; random fails over on quota errors.
pub async fn query(
    store: &ChatStore,
    input_query: &str,
    provider_id: Option<&str>,
    session_id: Option<&str>,
) -> Result<(String, Vec<SearchResult>), WebSearchError> {
    let choice = if provider_id.is_none() {
        selection(store).await
    } else {
        None
    };
    if matches!(choice, Some(Selection::Disabled)) {
        return Err(WebSearchError {
            message: "Web search is disabled".to_string(),
            provider_id: None,
            status: None,
            retry_after: None,
            tool_error: false,
        });
    }
    let mut current: Option<(String, String, SearchFn)> = None;
    if let Some(wanted) = provider_id {
        let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
        let found = guard
            .providers
            .get(wanted)
            .filter(|_| provider_listed(wanted))
            .map(|(name, search)| (wanted.to_string(), name.clone(), search.clone()));
        drop(guard);
        current = found;
        if current.is_none() {
            return Err(WebSearchError {
                message: format!("search provider not found: {wanted}"),
                provider_id: Some(wanted.to_string()),
                status: None,
                retry_after: None,
                tool_error: false,
            });
        }
    } else {
        match &choice {
            Some(Selection::Provider(id)) => {
                let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
                current = guard
                    .providers
                    .get(id)
                    .filter(|_| provider_listed(id))
                    .map(|(name, search)| (id.clone(), name.clone(), search.clone()));
            }
            Some(Selection::Random) => {
                // Resolved below in the failover loop.
            }
            _ => {
                let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
                current = guard.providers.values().next().map(|(name, search)| {
                    let id = guard
                        .providers
                        .iter()
                        .find(|(_, (_, candidate))| std::sync::Arc::ptr_eq(candidate, search))
                        .map(|(id, _)| id.clone())
                        .unwrap_or_default();
                    (id, name.clone(), search.clone())
                });
            }
        }
    }
    let random_mode = matches!(choice, Some(Selection::Random));
    if random_mode {
        current = random_provider(session_id, &std::collections::HashSet::new()).or(current);
    }
    let Some((provider_id, _name, search)) = current else {
        return Err(WebSearchError {
            message: "a web search provider is required".to_string(),
            provider_id: None,
            status: None,
            retry_after: None,
            tool_error: false,
        });
    };
    let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut current = (provider_id, search);
    loop {
        attempted.insert(current.0.clone());
        // Cooling-down providers skip execution in random mode.
        let cooling = {
            let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
            guard
                .cooldowns
                .get(&current.0)
                .is_some_and(|(until, _)| *until > now_ms())
        };
        if !(random_mode && cooling) {
            match (current.1)(input_query.to_string()).await {
                Ok(results) => return Ok((current.0.clone(), results)),
                Err(cause) => {
                    let provider_id = current.0.clone();
                    let error = WebSearchError {
                        message: cause.message.clone(),
                        provider_id: Some(provider_id.clone()),
                        status: cause.status,
                        retry_after: cause.retry_after.clone(),
                        tool_error: cause.tool_error,
                    };
                    if !random_mode {
                        return Err(error);
                    }
                    let now = now_ms();
                    let Some(until) = failover_until(&error, now) else {
                        return Err(error);
                    };
                    registry()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .cooldowns
                        .insert(provider_id, (until, error.clone()));
                    match random_provider(session_id, &attempted) {
                        Some((next_id, _name, next_search)) => {
                            current = (next_id, next_search);
                            continue;
                        }
                        None => {
                            let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
                            if let Some((_, cooldown_error)) =
                                guard.cooldowns.values().next().cloned()
                            {
                                return Err(cooldown_error);
                            }
                            return Err(error);
                        }
                    }
                }
            }
        }
        // Cooling provider in random mode: fail over immediately.
        match random_provider(session_id, &attempted) {
            Some((next_id, _name, next_search)) => {
                current = (next_id, next_search);
            }
            None => {
                let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
                if let Some((_, cooldown_error)) = guard.cooldowns.values().next().cloned() {
                    return Err(cooldown_error);
                }
                return Err(WebSearchError {
                    message: "a web search provider is required".to_string(),
                    provider_id: None,
                    status: None,
                    retry_after: None,
                    tool_error: false,
                });
            }
        }
    }
}

/// Default provider info (upstream `defaultInfo`): None when
/// disabled or unset-unresolvable.
pub async fn default_provider(store: &ChatStore) -> Option<Value> {
    match selection(store).await {
        Some(Selection::Disabled) => None,
        Some(Selection::Provider(id)) => providers()
            .into_iter()
            .find(|provider| provider["id"] == id),
        Some(Selection::Random) => {
            let active = affinity()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&None)
                .cloned()
                .flatten();
            let listed = providers();
            active
                .as_ref()
                .and_then(|id| listed.iter().find(|p| p["id"] == *id).cloned())
                .or_else(|| listed.into_iter().next())
        }
        _ => providers().into_iter().next(),
    }
}

// ---------------------------------------------------------------------------
// Console hosted provider (upstream `search(providerID, connection)`)

/// Registers the Console hosted search provider (upstream registers
/// it only when the remote config selects it and a connection is
/// active; Stark registers it whenever a credential exists and the
/// caller is told it is the only provider).
/// Registers the Perplexity provider (upstream
/// `plugin/websearch/perplexity.ts`): listed only while a non-empty API
/// key credential or `PERPLEXITY_API_KEY` exists.
pub fn register_perplexity_provider(store: ChatStore) {
    let search: SearchFn = Arc::new(move |query: String| {
        let store = store.clone();
        Box::pin(async move { perplexity_search(&store, &query).await })
    });
    register_provider("perplexity", "Perplexity", search);
}

fn perplexity_error(message: impl Into<String>) -> WebSearchError {
    WebSearchError {
        message: message.into(),
        provider_id: Some("perplexity".to_string()),
        status: None,
        retry_after: None,
        tool_error: false,
    }
}

async fn perplexity_search(
    store: &ChatStore,
    query: &str,
) -> Result<Vec<SearchResult>, WebSearchError> {
    let credential_key = store
        .credential_active(PERPLEXITY_INTEGRATION_ID)
        .await
        .ok()
        .flatten()
        .filter(|record| credential_is_key(&record.value))
        .and_then(|record| {
            record
                .value
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let Some(key) = credential_key.or_else(perplexity_env_key) else {
        return Err(perplexity_error(
            "Connect Perplexity with an API key to use web search",
        ));
    };
    let client = console_access::http_client().map_err(perplexity_error)?;
    let response = client
        .post("https://api.perplexity.ai/search")
        .header("User-Agent", format!("stark/{}", env!("CARGO_PKG_VERSION")))
        .header(
            "X-Pplx-Integration",
            format!("opencode/{}", env!("CARGO_PKG_VERSION")),
        )
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {key}"))
        .json(&json!({"query": query, "max_results": 8}))
        .send()
        .await
        .map_err(|error| perplexity_error(error.to_string()))?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if !(200..300).contains(&status) {
        return Err(WebSearchError {
            message: format!("Perplexity answered {status}"),
            provider_id: Some("perplexity".to_string()),
            status: Some(status),
            retry_after,
            tool_error: false,
        });
    }
    let body = response
        .json::<Value>()
        .await
        .map_err(|error| perplexity_error(error.to_string()))?;
    Ok(body
        .get("results")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let url = item.get("url").and_then(Value::as_str)?;
                    let title = item.get("title").and_then(Value::as_str);
                    let snippet = item
                        .get("snippet")
                        .and_then(Value::as_str)
                        .filter(|snippet| !snippet.is_empty());
                    let published = item
                        .get("date")
                        .and_then(Value::as_str)
                        .and_then(|date| {
                            chrono::DateTime::parse_from_rfc3339(date)
                                .or_else(|_| chrono::DateTime::parse_from_rfc2822(date))
                                .ok()
                        })
                        .map(|date| date.timestamp_millis());
                    Some(SearchResult {
                        url: url.to_string(),
                        title: title.map(str::to_string),
                        content: snippet.map(str::to_string),
                        published,
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

pub fn register_console_provider(store: ChatStore) {
    let search: SearchFn = Arc::new(move |query: String| {
        let store = store.clone();
        Box::pin(async move { console_search(&store, &query).await })
    });
    register_provider("opencode", "OpenCode Web Search", search);
}

async fn console_search(
    store: &ChatStore,
    query: &str,
) -> Result<Vec<SearchResult>, WebSearchError> {
    let record: CredentialRecord = store
        .credential_active(console_access::INTEGRATION_ID)
        .await
        .map_err(|error| WebSearchError {
            message: error.to_string(),
            provider_id: Some("opencode".to_string()),
            status: None,
            retry_after: None,
            tool_error: false,
        })?
        .ok_or_else(|| WebSearchError {
            message: "OpenCode Console is not connected".to_string(),
            provider_id: Some("opencode".to_string()),
            status: None,
            retry_after: None,
            tool_error: false,
        })?;
    let value = console_access::effective_console_credential(store, &record)
        .await
        .map_err(|error| WebSearchError {
            message: error,
            provider_id: Some("opencode".to_string()),
            status: None,
            retry_after: None,
            tool_error: false,
        })?;
    if value.get("type").and_then(Value::as_str) == Some("external") {
        return Err(WebSearchError {
            message: "OpenCode Console is not connected".to_string(),
            provider_id: Some("opencode".to_string()),
            status: None,
            retry_after: None,
            tool_error: false,
        });
    }
    let server = console_access::normalize_server(&console_access::console_server(&value))
        .unwrap_or_else(|_| console_access::console_server(&value));
    let client = console_access::http_client().map_err(|error| WebSearchError {
        message: error,
        provider_id: Some("opencode".to_string()),
        status: None,
        retry_after: None,
        tool_error: false,
    })?;
    let mut request = client
        .post(format!("{server}/api/websearch"))
        .header("accept", "application/json");
    for (name, header_value) in console_access::console_headers(&value) {
        request = request.header(name, header_value);
    }
    let work = async {
        let response = request
            .json(&json!({"query": query, "providerID": "opencode"}))
            .send()
            .await
            .map_err(|error| WebSearchError {
                message: error.to_string(),
                provider_id: Some("opencode".to_string()),
                status: None,
                retry_after: None,
                tool_error: false,
            })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(WebSearchError {
                message: format!("OpenCode Console answered {status}"),
                provider_id: Some("opencode".to_string()),
                status: Some(status),
                retry_after,
                tool_error: false,
            });
        }
        Ok(body)
    };
    let body = match tokio::time::timeout(Duration::from_secs(25), work).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(WebSearchError {
                message: "OpenCode web search request timed out".to_string(),
                provider_id: Some("opencode".to_string()),
                status: None,
                retry_after: None,
                tool_error: false,
            });
        }
    };
    let returned = body
        .get("providerID")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if returned != "opencode" {
        return Err(WebSearchError {
            message: format!(
                "OpenCode web search returned provider {returned} instead of opencode"
            ),
            provider_id: Some("opencode".to_string()),
            status: None,
            retry_after: None,
            tool_error: false,
        });
    }
    Ok(body
        .get("results")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(SearchResult {
                        url: item.get("url")?.as_str()?.to_string(),
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        content: item
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        published: item
                            .get("time")
                            .and_then(|time| time.get("published"))
                            .and_then(Value::as_i64),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_and_failover_windows() {
        assert_eq!(cooldown_millis(Some("90"), 0), 90_000);
        assert_eq!(cooldown_millis(Some("-5"), 0), 60_000);
        assert_eq!(cooldown_millis(None, 0), 60_000);
        let quota = WebSearchError {
            message: "x".into(),
            provider_id: None,
            status: Some(429),
            retry_after: Some("30".into()),
            tool_error: false,
        };
        assert_eq!(failover_until(&quota, 1000), Some(31_000));
        let auth = WebSearchError {
            status: Some(401),
            ..quota.clone()
        };
        assert_eq!(failover_until(&auth, 1000), None);
    }

    #[tokio::test]
    async fn selection_round_trip_and_unknown_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        assert_eq!(selection(&store).await, None);
        select(&store, &Selection::Random).await.unwrap();
        assert_eq!(selection(&store).await, Some(Selection::Random));
        select(&store, &Selection::Provider("nope".into()))
            .await
            .unwrap();
        assert_eq!(selection(&store).await, Some(Selection::Unset));
        select(&store, &Selection::Disabled).await.unwrap();
        assert_eq!(selection(&store).await, Some(Selection::Disabled));
        assert!(!available(&store).await);
    }
}
