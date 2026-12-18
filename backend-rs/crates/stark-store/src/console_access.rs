//! Console access primitives — upstream
//! `packages/core/src/console-access.ts` plus the device-token
//! refresh from `plugin/provider/opencode.ts`. Lives below
//! stark-tools/stark-core so both artifact transport and Console
//! flows share one implementation.

use std::time::Duration;

use serde_json::{Value, json};

use crate::{ChatStore, CredentialRecord};

/// Upstream `ConsoleAccess.defaultServer`.
pub const DEFAULT_SERVER: &str = "https://opencode.ai/console";
/// Upstream integration id for the Console provider sign-in.
pub const INTEGRATION_ID: &str = "opencode";
const CLIENT_ID: &str = "opencode-cli";

/// Upstream `ConsoleAccess.server`: the credential's metadata
/// server, with the retired `console.opencode.ai` host rewritten
/// onto the default server path-for-path.
pub fn console_server(value: &Value) -> String {
    let raw = value
        .get("metadata")
        .and_then(|metadata| metadata.get("server"))
        .and_then(Value::as_str)
        .filter(|server| !server.trim().is_empty())
        .unwrap_or(DEFAULT_SERVER);
    let is_retired_host =
        raw == "https://console.opencode.ai" || raw.starts_with("https://console.opencode.ai/");
    if is_retired_host {
        format!(
            "{DEFAULT_SERVER}{}",
            &raw["https://console.opencode.ai".len()..]
        )
    } else {
        raw.to_string()
    }
}

/// Upstream `normalizeServer`: parse, require http(s), strip
/// trailing path slashes.
pub fn normalize_server(input: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(input).map_err(|_| format!("Invalid OpenCode server URL: {input}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("Invalid OpenCode server URL: {input}"));
    }
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(url.path().trim_end_matches('/'));
    Ok(out)
}

/// Upstream `ConsoleAccess.headers`: bearer token plus `x-org-id`
/// when metadata names an org.
pub fn console_headers(value: &Value) -> Vec<(String, String)> {
    let token = if value.get("type").and_then(Value::as_str) == Some("oauth") {
        value
            .get("access")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else {
        value
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut headers = vec![("authorization".to_string(), format!("Bearer {token}"))];
    if let Some(org) = value
        .get("metadata")
        .and_then(|metadata| metadata.get("orgID"))
        .and_then(Value::as_str)
    {
        headers.push(("x-org-id".to_string(), org.to_string()));
    }
    headers
}

pub fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| error.to_string())
}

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

/// Upstream `oauth().refresh`: exchange the refresh token, persist
/// the rotated credential in place. `invalid_grant` → signed out.
pub async fn refresh_console_credential(
    store: &ChatStore,
    record: &CredentialRecord,
) -> Result<Value, String> {
    let refresh = record
        .value
        .get("refresh")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let server = console_server(&record.value);
    let client = http_client()?;
    let (status, body) = post_json(
        &client,
        &format!("{server}/auth/device/token"),
        &json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "client_id": CLIENT_ID,
        }),
    )
    .await?;
    if status.as_u16() == 400 && body.get("error").and_then(Value::as_str) == Some("invalid_grant")
    {
        return Err("Reconnect OpenCode Console to continue.".to_string());
    }
    if !status.is_success() {
        return Err(format!("token refresh failed with {status}"));
    }
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let expires = chrono::Utc::now().timestamp_millis()
        + body.get("expires_in").and_then(Value::as_i64).unwrap_or(0) * 1000;
    let mut next = record.value.clone();
    next["access"] = json!(access);
    next["refresh"] = json!(new_refresh);
    next["expires"] = json!(expires);
    if let Some(org_id) = body.get("org_id").and_then(Value::as_str) {
        let existing_org = record
            .value
            .get("metadata")
            .and_then(|metadata| metadata.get("orgID"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let org_name = if existing_org == org_id {
            record
                .value
                .get("metadata")
                .and_then(|metadata| metadata.get("orgName"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| org_id.to_string())
        } else {
            org_id.to_string()
        };
        if let Some(metadata) = next.get_mut("metadata").and_then(Value::as_object_mut) {
            metadata.insert("orgID".to_string(), json!(org_id));
            metadata.insert("orgName".to_string(), json!(org_name));
        }
    }
    store
        .credential_update_value(&record.id, &next)
        .await
        .map_err(|error| error.to_string())?;
    // Upstream publishes `credential.updated` when a renewal leaves no
    // token: the connection now needs a new sign-in.
    let token = |value: &serde_json::Value, field: &str| {
        value
            .get(field)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.is_empty())
    };
    if !token(&next, "access")
        && !token(&next, "refresh")
        && (token(&record.value, "access") || token(&record.value, "refresh"))
    {
        crate::emit_credential_event(
            "credential.updated",
            &record.integration_id,
            Some(&record.id),
        );
    }
    Ok(next)
}

/// Active Console credential value, refreshing when expiring
/// (upstream `integration.connection.resolve`: 5-minute margin;
/// `expires === 0` never refreshes).
pub async fn effective_console_credential(
    store: &ChatStore,
    record: &CredentialRecord,
) -> Result<Value, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let expiring = record
        .value
        .get("expires")
        .and_then(Value::as_i64)
        .is_some_and(|expires| expires != 0 && expires - now <= 5 * 60 * 1000);
    if expiring && record.value.get("type").and_then(Value::as_str) == Some("oauth") {
        refresh_console_credential(store, record).await
    } else {
        Ok(record.value.clone())
    }
}
