//! Amazon Bedrock Converse protocol: request lowering, AWS event-stream
//! framing and stream parsing.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/protocols/bedrock-converse.ts`
//! and `bedrock-event-stream.ts` for Stark's message/tool surface, including
//! Claude adaptive/budgeted thinking, thinking block binding defaults,
//! reasoning signature/redacted replay, media lowering, automatic positional
//! `cachePoint` markers (Claude-id support, TTL, shared four-breakpoint cap)
//! and binary event-stream decoding.
//!
//! DIVERGES FROM vendor/opencode:
//! - SigV4 signing reads static credentials/region/auth mode from resolved
//!   model `native` settings and falls back to the environment/shared
//!   credentials file plus the web-identity, shared-config (credential_process,
//!   source_profile/credential_source role assumption and SSO token cache),
//!   container and instance-metadata credential providers.
//! - Stark's `ChatMessage` carries no explicit cache hints, so manual
//!   `CacheHint`s (including opaque inference-profile ARNs opting in through
//!   declared targets) are omitted; the automatic cache policy still emits
//!   `cachePoint` markers for matching Claude model ids. Request generation
//!   fields (`topP`, `topK`, `stop`) and `toolChoice` lower from model native
//!   settings. S3 audio/video references lower from declared media MIME and
//!   `s3://` URLs; per-tool-result error status is not represented.
//! - `ProviderEvent` has no `tool-input-error` event; malformed/partial tool
//!   input still finalizes with its raw JSON text and the core tool parser
//!   reports the error when the call runs.
//! - Generated media output events are not represented by `ProviderEvent`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::cache::{Breakpoints, CacheSetting, MessageMark};
use crate::{
    ChatMessage, ImagePart, ProviderConfig, ProviderError, ProviderEvent, ProviderProtocol,
    ProviderSession, Usage, js_json, wrap_system_update,
};

const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const MIN_THINKING_BUDGET: f64 = 1024.0;

fn invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
        retryable: None,
    }
}

fn stream_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Stream {
        message: message.into(),
        retry_after: None,
    }
}

fn encode_uri_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.as_bytes() {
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
            | b')' => output.push(*byte as char),
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

pub(crate) fn endpoint(config: &ProviderConfig) -> String {
    let options = parse_auth_options(None);
    endpoint_with_region(config, &resolve_region(&options))
}

pub(crate) fn endpoint_for(config: &ProviderConfig, native: Option<&Value>) -> String {
    let options = parse_auth_options(native);
    endpoint_with_region(config, &resolve_region(&options))
}

fn endpoint_with_region(config: &ProviderConfig, region: &str) -> String {
    let configured = config.base_url.trim().trim_end_matches('/');
    let base = if configured.is_empty() {
        format!("https://bedrock-runtime.{region}.amazonaws.com")
    } else {
        configured
            .replace("${AWS_REGION}", region)
            .replace("${AWS_DEFAULT_REGION}", region)
            .replace("${region}", region)
    };
    if base.ends_with("/converse-stream") {
        return base;
    }
    format!(
        "{base}/model/{}/converse-stream",
        encode_uri_component(config.model.trim())
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StaticCredentials {
    pub region: Option<String>,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthMode {
    Bearer,
    SigV4,
}

#[derive(Clone, Debug, Default)]
struct AuthOptions {
    mode: Option<AuthMode>,
    region: Option<String>,
    profile: Option<String>,
    credentials: Option<StaticCredentials>,
}

#[derive(Clone, Debug)]
pub(crate) enum RequestAuth {
    Bearer(String),
    SigV4 {
        credentials: StaticCredentials,
        region: String,
    },
}

fn parse_static_credentials(value: &Value) -> Option<StaticCredentials> {
    let object = value.as_object()?;
    let access_key_id = object.get("accessKeyId")?.as_str()?.to_string();
    let secret_access_key = object.get("secretAccessKey")?.as_str()?.to_string();
    let region = object
        .get("region")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_token = object
        .get("sessionToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(StaticCredentials {
        region,
        access_key_id,
        secret_access_key,
        session_token,
    })
}

fn parse_auth_options(native: Option<&Value>) -> AuthOptions {
    let mut options = AuthOptions::default();
    let Some(object) = native.and_then(Value::as_object) else {
        return options;
    };
    options.mode = match object.get("auth").and_then(Value::as_str) {
        Some("bearer") => Some(AuthMode::Bearer),
        Some("sigv4") => Some(AuthMode::SigV4),
        _ => None,
    };
    options.region = object
        .get("region")
        .and_then(Value::as_str)
        .map(str::to_string);
    options.profile = object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_string);
    options.credentials = object.get("credentials").and_then(parse_static_credentials);
    options
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_region(options: &AuthOptions) -> String {
    if let Some(region) = options
        .region
        .as_deref()
        .filter(|region| !region.is_empty())
    {
        return region.to_string();
    }
    if let Some(credentials) = &options.credentials
        && let Some(region) = credentials
            .region
            .as_deref()
            .filter(|region| !region.is_empty())
    {
        return region.to_string();
    }
    env_nonempty("AWS_REGION")
        .or_else(|| env_nonempty("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|| "us-east-1".to_string())
}

fn home_dir() -> Option<PathBuf> {
    env_nonempty("HOME")
        .or_else(|| env_nonempty("USERPROFILE"))
        .map(PathBuf::from)
}

fn parse_ini_profiles(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut profiles: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            current = Some(section.trim().to_string());
            continue;
        }
        let Some(section) = &current else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        profiles
            .entry(section.clone())
            .or_default()
            .insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    profiles
}

#[cfg(test)]
fn shared_credentials_from_file(path: &Path, profile: &str) -> Option<StaticCredentials> {
    let text = std::fs::read_to_string(path).ok()?;
    let profiles = parse_ini_profiles(&text);
    let values = profiles
        .get(profile)
        .or_else(|| profiles.get(&format!("profile {profile}")))?;
    let access_key_id = values.get("aws_access_key_id")?.clone();
    let secret_access_key = values.get("aws_secret_access_key")?.clone();
    let session_token = values.get("aws_session_token").cloned();
    Some(StaticCredentials {
        region: values.get("region").cloned(),
        access_key_id,
        secret_access_key,
        session_token,
    })
}

fn env_credentials(region: &str) -> Option<StaticCredentials> {
    let access_key_id = env_nonempty("AWS_ACCESS_KEY_ID")?;
    let secret_access_key = env_nonempty("AWS_SECRET_ACCESS_KEY")?;
    Some(StaticCredentials {
        region: Some(region.to_string()),
        access_key_id,
        secret_access_key,
        session_token: env_nonempty("AWS_SESSION_TOKEN"),
    })
}

fn shared_credentials_path() -> Option<PathBuf> {
    env_nonempty("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".aws").join("credentials")))
}

fn shared_config_path() -> Option<PathBuf> {
    env_nonempty("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".aws").join("config")))
}

fn section_values(
    profiles: &HashMap<String, HashMap<String, String>>,
    profile: &str,
) -> Option<HashMap<String, String>> {
    profiles
        .get(profile)
        .or_else(|| profiles.get(&format!("profile {profile}")))
        .cloned()
}

fn profile_values_from_file(path: &Path, profile: &str) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let profiles = parse_ini_profiles(&text);
    section_values(&profiles, profile)
}

#[derive(Clone, Debug)]
struct SharedProfile {
    values: HashMap<String, String>,
    config_dir: Option<PathBuf>,
}

fn load_shared_profile(profile: &str) -> Option<SharedProfile> {
    let mut values = HashMap::new();
    let mut config_dir = None;
    if let Some(path) = shared_config_path()
        && let Some(section) = profile_values_from_file(&path, profile)
    {
        config_dir = path.parent().map(Path::to_path_buf);
        values.extend(section);
    }
    if let Some(path) = shared_credentials_path()
        && let Some(section) = profile_values_from_file(&path, profile)
    {
        values.extend(section);
    }
    (!values.is_empty()).then_some(SharedProfile { values, config_dir })
}

#[cfg(test)]
fn default_chain_credentials(
    options: &AuthOptions,
    region: &str,
) -> Result<StaticCredentials, ProviderError> {
    if let Some(credentials) = env_credentials(region) {
        return Ok(credentials);
    }
    let profile = options
        .profile
        .clone()
        .or_else(|| env_nonempty("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    let path = shared_credentials_path();
    if let Some(path) = path
        && let Some(mut credentials) = shared_credentials_from_file(&path, &profile)
    {
        credentials.region = Some(region.to_string());
        return Ok(credentials);
    }
    if let Some(shared) = load_shared_profile(&profile)
        && let (Some(access_key_id), Some(secret_access_key)) = (
            shared.values.get("aws_access_key_id").cloned(),
            shared.values.get("aws_secret_access_key").cloned(),
        )
    {
        return Ok(StaticCredentials {
            region: Some(region.to_string()),
            access_key_id,
            secret_access_key,
            session_token: shared.values.get("aws_session_token").cloned(),
        });
    }
    Err(chain_error(format!(
        "unable to resolve credentials for profile '{profile}'"
    )))
}

fn chain_error(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 401,
        body: format!("AWS default credential chain failed: {}", message.into()),
        retry_after: None,
        retryable: None,
    }
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let value = xml[start..end].trim();
    Some(
        value
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

fn sts_failure(action: &str, status: reqwest::StatusCode, body: &str) -> ProviderError {
    let code = xml_tag(body, "Code");
    let message = xml_tag(body, "Message")
        .unwrap_or_else(|| body.trim().chars().take(300).collect::<String>());
    let detail = match code {
        Some(code) if !code.is_empty() && !message.is_empty() => format!("{code}: {message}"),
        Some(code) if !code.is_empty() => code,
        _ if !message.is_empty() => message,
        _ => format!("HTTP {status}"),
    };
    chain_error(format!("{action} failed: {detail}"))
}

fn parse_sts_credentials(body: &str, region: &str) -> Result<StaticCredentials, ProviderError> {
    let access_key_id = xml_tag(body, "AccessKeyId")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| chain_error("STS response did not include AccessKeyId"))?;
    let secret_access_key = xml_tag(body, "SecretAccessKey")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| chain_error("STS response did not include SecretAccessKey"))?;
    let session_token = xml_tag(body, "SessionToken").filter(|value| !value.is_empty());
    Ok(StaticCredentials {
        region: Some(region.to_string()),
        access_key_id,
        secret_access_key,
        session_token,
    })
}

fn sts_endpoint(region: &str) -> String {
    if let Some(endpoint) = env_nonempty("AWS_ENDPOINT_URL_STS")
        .or_else(|| env_nonempty("AWS_STS_ENDPOINT"))
        .or_else(|| env_nonempty("AWS_ENDPOINT_URL"))
    {
        return endpoint.trim_end_matches('/').to_string();
    }
    if env_nonempty("AWS_STS_REGIONAL_ENDPOINTS")
        .is_some_and(|value| value.eq_ignore_ascii_case("regional"))
    {
        return format!("https://sts.{region}.amazonaws.com");
    }
    "https://sts.amazonaws.com".to_string()
}

async fn sts_post(
    client: &reqwest::Client,
    endpoint: &str,
    body: String,
    action: &str,
    source: Option<&StaticCredentials>,
    region: &str,
) -> Result<String, ProviderError> {
    let content_type = "application/x-www-form-urlencoded";
    let mut request = client
        .post(endpoint)
        .header("content-type", content_type)
        .timeout(std::time::Duration::from_secs(30));
    if let Some(source) = source {
        let headers = vec![("content-type".to_string(), content_type.to_string())];
        for (name, value) in sign_service_headers(
            "POST",
            endpoint,
            &headers,
            body.as_bytes(),
            source,
            region,
            "sts",
        ) {
            request = request.header(name, value);
        }
    }
    let response = request.body(body).send().await.map_err(|error| {
        chain_error(format!("{action} request failed: {}", error.without_url()))
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(sts_failure(action, status, &text));
    }
    Ok(text)
}

fn form_encode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(*byte as char)
            }
            b' ' => output.push_str("%20"),
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn form_body(fields: &[(&str, String)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn web_identity_credentials(
    client: &reqwest::Client,
    token_file: &str,
    role_arn: &str,
    session_name: Option<String>,
    region: &str,
) -> Result<StaticCredentials, ProviderError> {
    let token = std::fs::read_to_string(token_file)
        .map_err(|error| {
            chain_error(format!(
                "unable to read web identity token file '{token_file}': {error}"
            ))
        })?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(chain_error("web identity token file is empty"));
    }
    let session_name = session_name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("stark-session-{}", Utc::now().timestamp()));
    let body = form_body(&[
        ("Action", "AssumeRoleWithWebIdentity".to_string()),
        ("Version", "2011-06-15".to_string()),
        ("RoleArn", role_arn.to_string()),
        ("RoleSessionName", session_name),
        ("WebIdentityToken", token),
    ]);
    let endpoint = sts_endpoint(region);
    let xml = sts_post(
        client,
        &endpoint,
        body,
        "AssumeRoleWithWebIdentity",
        None,
        region,
    )
    .await?;
    parse_sts_credentials(&xml, region)
}

async fn assume_role_credentials(
    client: &reqwest::Client,
    source: &StaticCredentials,
    role_arn: &str,
    session_name: Option<String>,
    external_id: Option<String>,
    region: &str,
) -> Result<StaticCredentials, ProviderError> {
    let session_name = session_name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("stark-session-{}", Utc::now().timestamp()));
    let mut fields = vec![
        ("Action", "AssumeRole".to_string()),
        ("Version", "2011-06-15".to_string()),
        ("RoleArn", role_arn.to_string()),
        ("RoleSessionName", session_name),
    ];
    if let Some(external_id) = external_id.filter(|value| !value.is_empty()) {
        fields.push(("ExternalId", external_id));
    }
    let body = form_body(&fields);
    let endpoint = sts_endpoint(region);
    let xml = sts_post(client, &endpoint, body, "AssumeRole", Some(source), region).await?;
    parse_sts_credentials(&xml, region)
}

fn sha1_hex(value: &str) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(value.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sso_cache_dir() -> Option<PathBuf> {
    env_nonempty("AWS_SSO_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".aws").join("sso").join("cache")))
}

fn sso_cache_candidates(cache_dir: &Path, names: &[String]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for name in names {
        let path = cache_dir.join(format!("{}.json", sha1_hex(name)));
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

async fn sso_credentials(
    client: &reqwest::Client,
    profile: &SharedProfile,
    region: &str,
) -> Result<Option<StaticCredentials>, ProviderError> {
    let values = &profile.values;
    let session_name = values.get("sso_session").cloned();
    let mut sso_start_url = values.get("sso_start_url").cloned();
    let mut sso_region = values.get("sso_region").cloned();
    if let Some(session) = &session_name
        && let Some(config_path) = shared_config_path()
        && let Some(section) =
            profile_values_from_file(&config_path, &format!("sso-session {session}"))
    {
        if sso_start_url.is_none() {
            sso_start_url = section.get("sso_start_url").cloned();
        }
        if sso_region.is_none() {
            sso_region = section.get("sso_region").cloned();
        }
    }
    if values.get("sso_start_url").is_none() && session_name.is_none() {
        return Ok(None);
    }
    let account_id = values
        .get("sso_account_id")
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| chain_error("SSO profile is missing sso_account_id"))?;
    let role_name = values
        .get("sso_role_name")
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| chain_error("SSO profile is missing sso_role_name"))?;
    let sso_region = sso_region
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| region.to_string());
    let cache_dir =
        sso_cache_dir().ok_or_else(|| chain_error("could not locate AWS SSO cache directory"))?;
    let mut names = Vec::new();
    if let Some(session) = &session_name {
        names.push(session.clone());
    }
    if let Some(url) = &sso_start_url {
        names.push(url.clone());
    }
    let Some(path) = sso_cache_candidates(&cache_dir, &names)
        .into_iter()
        .find(|path| path.is_file())
    else {
        return Err(chain_error(format!(
            "unable to load SSO token cache for profile (checked {})",
            cache_dir.display()
        )));
    };
    let text = std::fs::read_to_string(&path).map_err(|error| {
        chain_error(format!(
            "unable to read SSO token cache '{}': {error}",
            path.display()
        ))
    })?;
    let token: Value = serde_json::from_str(&text)
        .map_err(|error| chain_error(format!("invalid SSO token cache: {error}")))?;
    let access_token = token
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| chain_error("SSO token cache is missing accessToken"))?;
    if let Some(expires) = token.get("expiresAt").and_then(Value::as_str)
        && let Ok(expires) = DateTime::parse_from_rfc3339(expires)
        && expires.with_timezone(&Utc) <= Utc::now()
    {
        return Err(chain_error("SSO session token has expired"));
    }
    let endpoint = env_nonempty("AWS_ENDPOINT_URL_SSO")
        .or_else(|| env_nonempty("AWS_ENDPOINT_URL"))
        .unwrap_or_else(|| format!("https://portal.sso.{sso_region}.amazonaws.com"));
    let url = format!(
        "{}/federation/credentials?account_id={}&role_name={}",
        endpoint.trim_end_matches('/'),
        form_encode(&account_id),
        form_encode(&role_name)
    );
    let response = client
        .get(url)
        .header("x-amz-sso_bearer_token", access_token)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| {
            chain_error(format!(
                "SSO GetRoleCredentials request failed: {}",
                error.without_url()
            ))
        })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(chain_error(format!(
            "SSO GetRoleCredentials failed (HTTP {status}): {}",
            text.trim().chars().take(300).collect::<String>()
        )));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| chain_error(format!("invalid SSO credentials response: {error}")))?;
    let credentials = value
        .get("roleCredentials")
        .and_then(Value::as_object)
        .ok_or_else(|| chain_error("SSO credentials response is missing roleCredentials"))?;
    let field = |name: &str| {
        credentials
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let access_key_id = field("accessKeyId")
        .ok_or_else(|| chain_error("SSO credentials response is missing accessKeyId"))?;
    let secret_access_key = field("secretAccessKey")
        .ok_or_else(|| chain_error("SSO credentials response is missing secretAccessKey"))?;
    Ok(Some(StaticCredentials {
        region: Some(region.to_string()),
        access_key_id,
        secret_access_key,
        session_token: field("sessionToken"),
    }))
}

fn process_credentials(command: &str, region: &str) -> Result<StaticCredentials, ProviderError> {
    let output = if cfg!(windows) {
        let mut command_builder = std::process::Command::new("cmd");
        command_builder.args(["/C", command]);
        command_builder.output()
    } else {
        let mut command_builder = std::process::Command::new("sh");
        command_builder.args(["-c", command]);
        command_builder.output()
    }
    .map_err(|error| chain_error(format!("credential_process failed to start: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(chain_error(format!(
            "credential_process exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(&stdout).map_err(|error| {
        chain_error(format!("credential_process returned invalid JSON: {error}"))
    })?;
    if value.get("Version").and_then(Value::as_u64) != Some(1) {
        return Err(chain_error("credential_process must return Version 1"));
    }
    let access_key_id = value
        .get("AccessKeyId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| chain_error("credential_process output is missing AccessKeyId"))?
        .to_string();
    let secret_access_key = value
        .get("SecretAccessKey")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| chain_error("credential_process output is missing SecretAccessKey"))?
        .to_string();
    Ok(StaticCredentials {
        region: Some(region.to_string()),
        access_key_id,
        secret_access_key,
        session_token: value
            .get("SessionToken")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

fn profile_relative_path(profile: &SharedProfile, path: &str) -> String {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.to_string_lossy().to_string();
    }
    profile
        .config_dir
        .as_ref()
        .map(|dir| dir.join(path).to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

async fn profile_credentials(
    client: &reqwest::Client,
    profile: &SharedProfile,
    region: &str,
    depth: usize,
) -> Result<Option<StaticCredentials>, ProviderError> {
    if depth > 8 {
        return Err(chain_error("AWS profile source chain is too deep"));
    }
    let values = &profile.values;
    if let Some(command) = values
        .get("credential_process")
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(process_credentials(command, region)?));
    }
    if let Some(role_arn) = values.get("role_arn").filter(|value| !value.is_empty())
        && let Some(token_file) = values
            .get("web_identity_token_file")
            .filter(|value| !value.is_empty())
    {
        let token_file = profile_relative_path(profile, token_file);
        return Ok(Some(
            web_identity_credentials(
                client,
                &token_file,
                role_arn,
                values.get("role_session_name").cloned(),
                region,
            )
            .await?,
        ));
    }
    if (values.contains_key("sso_start_url") || values.contains_key("sso_session"))
        && let Some(credentials) = sso_credentials(client, profile, region).await?
    {
        return Ok(Some(credentials));
    }
    if let Some(role_arn) = values.get("role_arn").filter(|value| !value.is_empty()) {
        let source_profile = values
            .get("source_profile")
            .filter(|value| !value.is_empty())
            .cloned();
        let credential_source = values
            .get("credential_source")
            .filter(|value| !value.is_empty())
            .cloned();
        let source = if let Some(source_profile) = source_profile {
            let source = load_shared_profile(&source_profile).ok_or_else(|| {
                chain_error(format!(
                    "source_profile '{source_profile}' was not found in shared config"
                ))
            })?;
            Box::pin(profile_credentials(client, &source, region, depth + 1))
                .await?
                .ok_or_else(|| {
                    chain_error(format!(
                        "source_profile '{source_profile}' has no credentials"
                    ))
                })?
        } else if let Some(credential_source) = credential_source {
            match credential_source.to_ascii_lowercase().as_str() {
                "environment" => env_credentials(region).ok_or_else(|| {
                    chain_error("credential_source Environment has no credentials")
                })?,
                "ec2instancemetadata" => imds_credentials(client, region)
                    .await?
                    .ok_or_else(|| chain_error("EC2 instance metadata has no credentials"))?,
                "ecscontainer" => container_credentials(client, region)
                    .await?
                    .ok_or_else(|| chain_error("ECS container credentials are unavailable"))?,
                _ => {
                    return Err(chain_error(format!(
                        "unsupported credential_source '{credential_source}'"
                    )));
                }
            }
        } else {
            return Err(chain_error(
                "profile with role_arn requires source_profile or credential_source",
            ));
        };
        let credentials = assume_role_credentials(
            client,
            &source,
            role_arn,
            values.get("role_session_name").cloned(),
            values.get("external_id").cloned(),
            region,
        )
        .await?;
        return Ok(Some(credentials));
    }
    if let (Some(access_key_id), Some(secret_access_key)) = (
        values.get("aws_access_key_id").cloned(),
        values.get("aws_secret_access_key").cloned(),
    ) {
        return Ok(Some(StaticCredentials {
            region: Some(region.to_string()),
            access_key_id,
            secret_access_key,
            session_token: values.get("aws_session_token").cloned(),
        }));
    }
    Ok(None)
}

fn parse_credentials_json(value: &Value, region: &str) -> Result<StaticCredentials, ProviderError> {
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let access_key_id = field("AccessKeyId")
        .or_else(|| field("accessKeyId"))
        .ok_or_else(|| chain_error("credentials response is missing AccessKeyId"))?;
    let secret_access_key = field("SecretAccessKey")
        .or_else(|| field("secretAccessKey"))
        .ok_or_else(|| chain_error("credentials response is missing SecretAccessKey"))?;
    let session_token = field("Token").or_else(|| field("sessionToken"));
    Ok(StaticCredentials {
        region: Some(region.to_string()),
        access_key_id,
        secret_access_key,
        session_token,
    })
}

async fn container_credentials(
    client: &reqwest::Client,
    region: &str,
) -> Result<Option<StaticCredentials>, ProviderError> {
    let url = if let Some(full) = env_nonempty("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
        full
    } else if let Some(relative) = env_nonempty("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
        if relative.starts_with('/') {
            format!("http://169.254.170.2{relative}")
        } else {
            format!("http://169.254.170.2/{relative}")
        }
    } else {
        return Ok(None);
    };
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(chain_error(format!(
            "container credentials URI must be HTTP(S): {url}"
        )));
    }
    let mut request = client.get(&url).timeout(std::time::Duration::from_secs(5));
    if let Some(path) = env_nonempty("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        let token = std::fs::read_to_string(&path)
            .map_err(|error| chain_error(format!("unable to read container token file: {error}")))?
            .trim()
            .to_string();
        request = request.header("authorization", token);
    } else if let Some(token) = env_nonempty("AWS_CONTAINER_AUTHORIZATION_TOKEN") {
        request = request.header("authorization", token);
    }
    let response = request.send().await.map_err(|error| {
        chain_error(format!(
            "container credentials request failed: {}",
            error.without_url()
        ))
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(chain_error(format!(
            "container credentials endpoint returned HTTP {status}: {}",
            text.trim().chars().take(300).collect::<String>()
        )));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| chain_error(format!("invalid container credentials JSON: {error}")))?;
    Ok(Some(parse_credentials_json(&value, region)?))
}

async fn imds_credentials(
    client: &reqwest::Client,
    region: &str,
) -> Result<Option<StaticCredentials>, ProviderError> {
    if env_nonempty("AWS_EC2_METADATA_DISABLED")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return Ok(None);
    }
    let base = env_nonempty("AWS_EC2_METADATA_SERVICE_ENDPOINT")
        .or_else(|| env_nonempty("AWS_METADATA_SERVICE_ENDPOINT"))
        .unwrap_or_else(|| "http://169.254.169.254".to_string());
    let base = base.trim_end_matches('/').to_string();
    let mut token: Option<String> = None;
    if let Ok(response) = client
        .put(format!("{base}/latest/api/token"))
        .header("X-aws-ec2-metadata-token-ttl-seconds", "21600")
        .timeout(std::time::Duration::from_secs(1))
        .send()
        .await
        && response.status().is_success()
    {
        token = response
            .text()
            .await
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
    }
    if token.is_none()
        && env_nonempty("AWS_EC2_METADATA_V1_DISABLED")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return Err(chain_error(
            "IMDSv2 token request failed and IMDSv1 is disabled",
        ));
    }
    let get = |url: String| {
        let client = client.clone();
        let token = token.clone();
        async move {
            let mut request = client.get(url).timeout(std::time::Duration::from_secs(1));
            if let Some(token) = token {
                request = request.header("X-aws-ec2-metadata-token", token);
            }
            request.send().await
        }
    };
    let role_response =
        match get(format!("{base}/latest/meta-data/iam/security-credentials/")).await {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                return Err(chain_error(format!(
                    "IMDS role listing failed with HTTP {}",
                    response.status()
                )));
            }
            Err(error) => {
                return Err(chain_error(format!(
                    "IMDS role listing request failed: {}",
                    error.without_url()
                )));
            }
        };
    let roles = role_response.text().await.unwrap_or_default();
    let Some(role) = roles
        .lines()
        .map(str::trim)
        .find(|role| !role.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let response = get(format!(
        "{base}/latest/meta-data/iam/security-credentials/{}",
        form_encode(&role)
    ))
    .await
    .map_err(|error| {
        chain_error(format!(
            "IMDS credentials request failed: {}",
            error.without_url()
        ))
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(chain_error(format!(
            "IMDS credentials request failed with HTTP {status}"
        )));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| chain_error(format!("invalid IMDS credentials JSON: {error}")))?;
    if let Some(code) = value.get("Code").and_then(Value::as_str)
        && code != "Success"
    {
        return Err(chain_error(format!(
            "IMDS credentials returned Code {code}"
        )));
    }
    Ok(Some(parse_credentials_json(&value, region)?))
}

async fn default_chain_credentials_async(
    client: &reqwest::Client,
    options: &AuthOptions,
    region: &str,
) -> Result<StaticCredentials, ProviderError> {
    if let Some(credentials) = env_credentials(region) {
        return Ok(credentials);
    }
    if let (Some(token_file), Some(role_arn)) = (
        env_nonempty("AWS_WEB_IDENTITY_TOKEN_FILE"),
        env_nonempty("AWS_ROLE_ARN"),
    ) {
        return web_identity_credentials(
            client,
            &token_file,
            &role_arn,
            env_nonempty("AWS_ROLE_SESSION_NAME"),
            region,
        )
        .await;
    }
    let explicit_profile = options.profile.is_some() || env_nonempty("AWS_PROFILE").is_some();
    let profile = options
        .profile
        .clone()
        .or_else(|| env_nonempty("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    let shared = load_shared_profile(&profile);
    if let Some(shared) = &shared
        && let Some(credentials) = profile_credentials(client, shared, region, 0).await?
    {
        return Ok(credentials);
    }
    if explicit_profile && shared.is_none() {
        return Err(chain_error(format!(
            "unable to resolve credentials for profile '{profile}'"
        )));
    }
    if let Some(credentials) = container_credentials(client, region).await? {
        return Ok(credentials);
    }
    if let Some(credentials) = imds_credentials(client, region).await? {
        return Ok(credentials);
    }
    Err(chain_error(format!(
        "unable to resolve credentials for profile '{profile}'"
    )))
}

enum PreparedAuth {
    Bearer(String),
    Static {
        credentials: StaticCredentials,
        region: String,
    },
    Chain {
        options: AuthOptions,
        region: String,
    },
}

fn prepare_request_auth(
    config: &ProviderConfig,
    native: Option<&Value>,
) -> Result<PreparedAuth, ProviderError> {
    let options = parse_auth_options(native);
    let configured_key =
        (!config.api_key.trim().is_empty()).then(|| config.api_key.trim().to_string());
    if options.mode == Some(AuthMode::SigV4) && configured_key.is_some() {
        return Err(ProviderError::HttpStatus {
            status: 400,
            body: "Amazon Bedrock SigV4 auth does not accept apiKey".to_string(),
            retry_after: None,
            retryable: None,
        });
    }
    let token = if options.mode == Some(AuthMode::SigV4) {
        None
    } else {
        configured_key
            .clone()
            .or_else(|| env_nonempty("AWS_BEARER_TOKEN_BEDROCK"))
    };
    if let Some(token) = token {
        return Ok(PreparedAuth::Bearer(token));
    }
    if options.mode == Some(AuthMode::Bearer) {
        return Err(ProviderError::HttpStatus {
            status: 400,
            body: "Amazon Bedrock bearer auth requires apiKey".to_string(),
            retry_after: None,
            retryable: None,
        });
    }
    let region = resolve_region(&options);
    if let Some(mut credentials) = options.credentials.clone() {
        credentials.region = Some(region.clone());
        return Ok(PreparedAuth::Static {
            credentials,
            region,
        });
    }
    Ok(PreparedAuth::Chain { options, region })
}

#[cfg(test)]
pub(crate) fn resolve_request_auth(
    config: &ProviderConfig,
    native: Option<&Value>,
) -> Result<RequestAuth, ProviderError> {
    match prepare_request_auth(config, native)? {
        PreparedAuth::Bearer(token) => Ok(RequestAuth::Bearer(token)),
        PreparedAuth::Static {
            credentials,
            region,
        } => Ok(RequestAuth::SigV4 {
            credentials,
            region,
        }),
        PreparedAuth::Chain { options, region } => {
            let credentials = default_chain_credentials(&options, &region)?;
            Ok(RequestAuth::SigV4 {
                credentials,
                region,
            })
        }
    }
}

/// Boxed so the large credential-chain state machine never inflates the
/// `Provider` request future (`run_agent` futures are stack-sensitive in
/// debug builds).
pub(crate) fn resolve_request_auth_async<'a>(
    client: &'a reqwest::Client,
    config: &'a ProviderConfig,
    native: Option<&'a Value>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<RequestAuth, ProviderError>> + Send + 'a>,
> {
    Box::pin(async move {
        match prepare_request_auth(config, native)? {
            PreparedAuth::Bearer(token) => Ok(RequestAuth::Bearer(token)),
            PreparedAuth::Static {
                credentials,
                region,
            } => Ok(RequestAuth::SigV4 {
                credentials,
                region,
            }),
            PreparedAuth::Chain { options, region } => {
                let credentials =
                    default_chain_credentials_async(client, &options, &region).await?;
                Ok(RequestAuth::SigV4 {
                    credentials,
                    region,
                })
            }
        }
    })
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        block[..digest.len()].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK_SIZE];
    let mut outer_pad = [0x5cu8; BLOCK_SIZE];
    for index in 0..BLOCK_SIZE {
        inner_pad[index] ^= block[index];
        outer_pad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner);
    let digest = outer.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn aws_uri_encode_query_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(*byte as char);
            }
            other => output.push_str(&format!("%{other:02X}")),
        }
    }
    output
}

fn split_url(url: &str) -> (String, String, String) {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let (authority, path_query) = match rest.split_once('/') {
        Some((authority, path)) => (authority.to_string(), format!("/{path}")),
        None => (rest.to_string(), "/".to_string()),
    };
    let (path, query) = match path_query.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (path_query, String::new()),
    };
    (authority, path, query)
}

fn canonical_query(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                aws_uri_encode_query_component(name),
                aws_uri_encode_query_component(value),
            )
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

#[allow(clippy::too_many_arguments)]
fn sign_request_headers_service_at(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &[u8],
    credentials: &StaticCredentials,
    region: &str,
    service: &str,
    now: DateTime<Utc>,
) -> Vec<(String, String)> {
    let (authority, path, query) = split_url(url);
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let datestamp = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(payload);
    let mut canonical_headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        canonical_headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    canonical_headers.insert("host".to_string(), authority.clone());
    canonical_headers.insert("x-amz-date".to_string(), amz_date.clone());
    canonical_headers.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
    if let Some(token) = &credentials.session_token {
        canonical_headers.insert("x-amz-security-token".to_string(), token.clone());
    }
    let mut canonical_header_text = String::new();
    for (name, value) in &canonical_headers {
        canonical_header_text.push_str(name);
        canonical_header_text.push(':');
        canonical_header_text.push_str(value);
        canonical_header_text.push('\n');
    }
    let signed_headers = canonical_headers
        .keys()
        .cloned()
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}
{path}
{}
{canonical_header_text}
{signed_headers}
{payload_hash}",
        canonical_query(&query)
    );
    let scope = format!("{datestamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256
{amz_date}
{scope}
{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let date_key = hmac_sha256(
        format!("AWS4{}", credentials.secret_access_key).as_bytes(),
        datestamp.as_bytes(),
    );
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, service.as_bytes());
    let signing_key = hmac_sha256(&service_key, b"aws4_request");
    let signature = hex_bytes(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    );
    let mut output = vec![
        ("host".to_string(), authority),
        ("x-amz-date".to_string(), amz_date),
        ("x-amz-content-sha256".to_string(), payload_hash),
        ("authorization".to_string(), authorization),
    ];
    if let Some(token) = &credentials.session_token {
        output.push(("x-amz-security-token".to_string(), token.clone()));
    }
    output
}

pub(crate) fn sign_request_headers_at(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &[u8],
    credentials: &StaticCredentials,
    region: &str,
    now: DateTime<Utc>,
) -> Vec<(String, String)> {
    sign_request_headers_service_at(
        method,
        url,
        headers,
        payload,
        credentials,
        region,
        "bedrock",
        now,
    )
}

pub(crate) fn sign_request_headers(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &[u8],
    credentials: &StaticCredentials,
    region: &str,
) -> Vec<(String, String)> {
    sign_request_headers_at(
        method,
        url,
        headers,
        payload,
        credentials,
        region,
        Utc::now(),
    )
}

fn sign_service_headers(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &[u8],
    credentials: &StaticCredentials,
    region: &str,
    service: &str,
) -> Vec<(String, String)> {
    sign_request_headers_service_at(
        method,
        url,
        headers,
        payload,
        credentials,
        region,
        service,
        Utc::now(),
    )
}

pub(crate) fn headers(
    config: &ProviderConfig,
    session: Option<ProviderSession<'_>>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![("content-type", "application/json".to_string())];
    headers.extend(crate::session_headers(config, session));
    headers
}

// =============================================================================
// Request body
// =============================================================================

pub(crate) struct RequestBody<'a> {
    pub config: &'a ProviderConfig,
    pub messages: &'a [ChatMessage],
    /// Projected model-facing tool specs (OpenAI Chat function shape).
    pub tools: &'a [Value],
    pub temperature: f64,
    pub effort: Option<&'a str>,
    pub max_output_tokens: Option<u64>,
    /// Resolved upstream model `native` provider options.
    pub native: Option<&'a Value>,
    /// Request-level cache policy (upstream `request.cache`).
    pub cache: CacheSetting,
}

#[derive(Clone, Debug, Default)]
struct ParsedOptions {
    thinking: Option<Map<String, Value>>,
    effort: Option<String>,
    service_tier: Option<String>,
    output_format: Option<ParsedOutputFormat>,
    guardrail: Option<Value>,
    request_metadata: Option<Value>,
    top_p: Option<f64>,
    top_k: Option<Value>,
    stop: Vec<String>,
    /// `None` = unset, `Some(None)` = explicit `none` (omit the choice),
    /// `Some(Some(value))` = Converse `toolChoice` object.
    tool_choice: Option<Option<Value>>,
    extra_fields: Map<String, Value>,
}

#[derive(Clone, Debug)]
struct ParsedOutputFormat {
    kind: String,
    schema: Value,
    name: Option<String>,
    description: Option<String>,
}

fn parse_thinking(value: &Value) -> Result<Map<String, Value>, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Bedrock Converse thinking must be an object"))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("Bedrock Converse thinking.type must be a string"))?;
    let mut output = Map::new();
    output.insert("type".to_string(), json!(kind));
    match kind {
        "enabled" => {
            let budget = object
                .get("budgetTokens")
                .and_then(Value::as_number)
                .cloned()
                .ok_or_else(|| {
                    invalid_request(
                        "Bedrock Converse thinking of type enabled requires numeric budgetTokens",
                    )
                })?;
            output.insert("budget_tokens".to_string(), Value::Number(budget));
        }
        "adaptive" => {
            if let Some(display) = object.get("display") {
                if !display.is_string() {
                    return Err(invalid_request(
                        "Bedrock Converse thinking.display must be a string",
                    ));
                }
                output.insert("display".to_string(), display.clone());
            }
        }
        "disabled" => {}
        other => {
            return Err(invalid_request(format!(
                "Bedrock Converse thinking.type must be enabled, adaptive or disabled, got '{other}'"
            )));
        }
    }
    Ok(output)
}

fn parse_output_format(value: &Value) -> Result<ParsedOutputFormat, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Bedrock Converse outputFormat must be an object"))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("Bedrock Converse outputFormat.type must be a string"))?
        .to_string();
    let schema = object
        .get("schema")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| invalid_request("Bedrock Converse outputFormat.schema must be an object"))?;
    let field = |name: &str| -> Result<Option<String>, ProviderError> {
        match object.get(name) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid_request(format!(
                "Bedrock Converse outputFormat.{name} must be a string"
            ))),
        }
    };
    let name = field("name")?;
    let description = field("description")?;
    Ok(ParsedOutputFormat {
        kind,
        schema,
        name,
        description,
    })
}

fn parse_guardrail(value: &Value) -> Result<Value, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Bedrock Converse guardrail must be an object"))?;
    let identifier = object
        .get("identifier")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("Bedrock Converse guardrail.identifier must be a string"))?;
    let version = object
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("Bedrock Converse guardrail.version must be a string"))?;
    let mut output = Map::new();
    output.insert("guardrailIdentifier".to_string(), json!(identifier));
    output.insert("guardrailVersion".to_string(), json!(version));
    if let Some(trace) = object.get("trace") {
        if !trace.is_string() {
            return Err(invalid_request(
                "Bedrock Converse guardrail.trace must be a string",
            ));
        }
        output.insert("trace".to_string(), trace.clone());
    }
    if let Some(mode) = object.get("streamProcessingMode") {
        if !mode.is_string() {
            return Err(invalid_request(
                "Bedrock Converse guardrail.streamProcessingMode must be a string",
            ));
        }
        output.insert("streamProcessingMode".to_string(), mode.clone());
    }
    Ok(Value::Object(output))
}

fn parse_request_metadata(value: &Value) -> Result<Value, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Bedrock Converse requestMetadata must be an object"))?;
    for (key, value) in object {
        if !value.is_string() {
            return Err(invalid_request(format!(
                "Bedrock Converse requestMetadata.{key} must be a string"
            )));
        }
    }
    Ok(Value::Object(object.clone()))
}

fn lower_tool_choice(choice: &crate::ToolChoice) -> Option<Value> {
    match choice {
        crate::ToolChoice::Auto { .. } => Some(json!({"auto": {}})),
        crate::ToolChoice::None { .. } => None,
        crate::ToolChoice::Required { .. } => Some(json!({"any": {}})),
        crate::ToolChoice::Tool { name, .. } => Some(json!({"tool": {"name": name}})),
    }
}

fn parse_native_options(native: Option<&Value>) -> Result<ParsedOptions, ProviderError> {
    let mut parsed = ParsedOptions::default();
    let Some(native) = native else {
        return Ok(parsed);
    };
    let object = native
        .as_object()
        .ok_or_else(|| invalid_request("Bedrock Converse provider options must be an object"))?;
    const KNOWN: [&str; 14] = [
        "thinking",
        "effort",
        "serviceTier",
        "outputFormat",
        "guardrail",
        "requestMetadata",
        "auth",
        "region",
        "profile",
        "credentials",
        "topP",
        "topK",
        "stop",
        "toolChoice",
    ];
    for (key, value) in object {
        if !KNOWN.contains(&key.as_str()) {
            parsed.extra_fields.insert(key.clone(), value.clone());
        }
    }
    if let Some(thinking) = object.get("thinking") {
        parsed.thinking = Some(parse_thinking(thinking)?);
    }
    if let Some(effort) = object.get("effort") {
        let Some(effort) = effort.as_str() else {
            return Err(invalid_request("Bedrock Converse effort must be a string"));
        };
        parsed.effort = Some(effort.to_string());
    }
    if let Some(service_tier) = object.get("serviceTier") {
        let Some(service_tier) = service_tier.as_str() else {
            return Err(invalid_request(
                "Bedrock Converse serviceTier must be a string",
            ));
        };
        parsed.service_tier = Some(service_tier.to_string());
    }
    if let Some(output_format) = object.get("outputFormat") {
        parsed.output_format = Some(parse_output_format(output_format)?);
    }
    if let Some(guardrail) = object.get("guardrail") {
        parsed.guardrail = Some(parse_guardrail(guardrail)?);
    }
    if let Some(request_metadata) = object.get("requestMetadata") {
        parsed.request_metadata = Some(parse_request_metadata(request_metadata)?);
    }
    if let Some(top_p) = object.get("topP") {
        let Some(value) = top_p.as_f64() else {
            return Err(invalid_request("Bedrock Converse topP must be a number"));
        };
        parsed.top_p = Some(value);
    }
    if let Some(top_k) = object.get("topK") {
        if !top_k.is_number() {
            return Err(invalid_request("Bedrock Converse topK must be a number"));
        }
        parsed.top_k = Some(top_k.clone());
    }
    if let Some(stop) = object.get("stop") {
        let Some(items) = stop.as_array() else {
            return Err(invalid_request(
                "Bedrock Converse stop must be an array of strings",
            ));
        };
        let mut sequences = Vec::with_capacity(items.len());
        for item in items {
            let Some(sequence) = item.as_str() else {
                return Err(invalid_request(
                    "Bedrock Converse stop must be an array of strings",
                ));
            };
            sequences.push(sequence.to_string());
        }
        parsed.stop = sequences;
    }
    if let Some(tool_choice) = object.get("toolChoice") {
        parsed.tool_choice = Some(lower_tool_choice(&crate::parse_tool_choice(tool_choice)?));
    }
    Ok(parsed)
}

#[derive(Clone, Debug)]
struct ClaudeInfo {
    major: u32,
    minor: u32,
}

static CLAUDE_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[./])claude-(?P<family>[a-z]+)-(?P<major>\d+)(?:[.-](?P<minor>\d{1,2}))?(?:$|[-:@])",
    )
    .expect("valid Bedrock Claude version regex")
});

fn claude_info(model_id: &str) -> Option<ClaudeInfo> {
    let lowered = model_id.to_lowercase();
    let captures = CLAUDE_VERSION.captures(&lowered)?;
    Some(ClaudeInfo {
        major: captures.name("major")?.as_str().parse().ok()?,
        minor: captures
            .name("minor")
            .and_then(|value| value.as_str().parse().ok())
            .unwrap_or(0),
    })
}

fn claude_at_least(model_id: &str, major: u32, minor: u32) -> bool {
    claude_info(model_id)
        .is_some_and(|info| info.major > major || (info.major == major && info.minor >= minor))
}

fn supports_adaptive_thinking(model_id: &str) -> bool {
    claude_at_least(model_id, 4, 6)
}

fn supports_thinking_block_binding(model_id: &str) -> bool {
    claude_at_least(model_id, 5, 1)
}

fn is_thinking_off(thinking: Option<&Map<String, Value>>) -> bool {
    thinking
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "disabled" | "between_tools"))
}

fn fit_thinking_budget(budget: &mut Value, max_tokens: Option<u64>) {
    let Some(max_tokens) = max_tokens else {
        return;
    };
    let Some(value) = budget.as_f64() else {
        return;
    };
    let maximum = max_tokens as f64;
    if value > maximum / 2.0 {
        let fitted = (maximum / 2.0).floor().max(MIN_THINKING_BUDGET);
        *budget = json!(fitted as u64);
    }
}

static NOVA2_MODEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bamazon\.nova-2-").expect("valid Bedrock Nova 2 regex"));

fn is_nova2(model_id: &str) -> bool {
    NOVA2_MODEL.is_match(model_id)
}

fn effort_fields(model_id: &str, effort: &str) -> Map<String, Value> {
    let mut fields = Map::new();
    if model_id.contains("anthropic") {
        fields.insert("output_config".to_string(), json!({"effort": effort}));
    } else if model_id.contains("openai.gpt-oss") {
        fields.insert("reasoning_effort".to_string(), json!(effort));
    } else if model_id.contains("openai.") || model_id.contains("xai.") {
        fields.insert("reasoning".to_string(), json!({"effort": effort}));
    } else {
        fields.insert(
            "reasoningConfig".to_string(),
            json!({"type": "enabled", "maxReasoningEffort": effort}),
        );
    }
    fields
}

fn normalize_tool_name(name: &str) -> String {
    let mut normalized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if normalized.is_empty() {
        normalized.push('_');
    }
    normalized
}

fn remove_empty_tool_input_keys(input: &Value) -> Value {
    match input {
        Value::Array(items) => {
            Value::Array(items.iter().map(remove_empty_tool_input_keys).collect())
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key.clone(), remove_empty_tool_input_keys(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn mistral_id_valid(id: &str) -> bool {
    id.len() == 9
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
}

fn fnv_base36(seed: u32, value: &str) -> String {
    let mut result = seed;
    for unit in value.encode_utf16() {
        result = (result ^ unit as u32).wrapping_mul(16_777_619);
    }
    let mut digits = Vec::new();
    let mut remaining = result;
    if remaining == 0 {
        digits.push('0');
    }
    while remaining > 0 {
        let digit = (remaining % 36) as u8;
        digits.push(if digit < 10 {
            (b'0' + digit) as char
        } else {
            (b'a' + digit - 10) as char
        });
        remaining /= 36;
    }
    let mut padded: String = digits.into_iter().rev().collect();
    while padded.len() < 7 {
        padded.insert(0, '0');
    }
    padded
}

fn mistral_id_hash(value: &str) -> String {
    let combined = format!(
        "{}{}",
        fnv_base36(2_166_132_261, value),
        fnv_base36(2_246_822_519, value)
    );
    let chars: Vec<char> = combined.chars().collect();
    if chars.len() <= 9 {
        combined
    } else {
        chars[chars.len() - 9..].iter().collect()
    }
}
struct ToolIdNormalizer {
    mistral: bool,
    used: HashSet<String>,
    normalized: HashMap<String, String>,
}

impl ToolIdNormalizer {
    fn new(messages: &[ChatMessage], model_id: &str) -> Self {
        let mistral = model_id.contains("mistral.");
        let mut used = HashSet::new();
        if mistral {
            for message in messages {
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        if mistral_id_valid(&call.id) {
                            used.insert(call.id.clone());
                        }
                    }
                }
                if let Some(id) = &message.tool_call_id
                    && mistral_id_valid(id)
                {
                    used.insert(id.clone());
                }
            }
        }
        Self {
            mistral,
            used,
            normalized: HashMap::new(),
        }
    }

    fn normalize(&mut self, id: &str) -> String {
        if !self.mistral || mistral_id_valid(id) {
            return id.to_string();
        }
        if let Some(existing) = self.normalized.get(id) {
            return existing.clone();
        }
        let mut attempt = 0u32;
        let mut candidate = mistral_id_hash(id);
        while self.used.contains(&candidate) {
            attempt = attempt.saturating_add(1);
            candidate = mistral_id_hash(&format!("{id}:{attempt}"));
        }
        self.used.insert(candidate.clone());
        self.normalized.insert(id.to_string(), candidate.clone());
        candidate
    }
}

fn decode_inline_media(image: &ImagePart) -> Result<String, ProviderError> {
    let Some((_, data)) = crate::image_inline_parts(image) else {
        return Err(invalid_request(
            "Bedrock Converse requires inline media (bytes or base64); url sources must be materialized first",
        ));
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&data)
        .map_err(|_| invalid_request("Bedrock Converse media data must be valid base64"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(decoded))
}

fn media_source(image: &ImagePart) -> Result<Value, ProviderError> {
    if let Some(uri) = crate::image_remote_url(image) {
        if uri.starts_with("s3://") {
            return Ok(json!({"s3Location": {"uri": uri}}));
        }
        return Err(invalid_request(
            "Bedrock Converse requires inline media (bytes or base64); url sources must be materialized first",
        ));
    }
    Ok(json!({"bytes": decode_inline_media(image)?}))
}

fn image_format(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpeg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn audio_format(mime: &str) -> Option<&'static str> {
    match mime {
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Some("wav"),
        "audio/opus" => Some("opus"),
        "audio/aac" => Some("aac"),
        "audio/x-aac" => Some("x-aac"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/mp4" => Some("mp4"),
        "audio/ogg" => Some("ogg"),
        "audio/mkv" => Some("mkv"),
        "audio/mka" | "audio/x-matroska" => Some("mka"),
        "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/mpga" => Some("mpga"),
        "audio/pcm" => Some("pcm"),
        "audio/webm" => Some("webm"),
        _ => None,
    }
}

fn video_format(mime: &str) -> Option<&'static str> {
    match mime {
        "video/x-matroska" => Some("mkv"),
        "video/quicktime" => Some("mov"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/x-flv" => Some("flv"),
        "video/mpeg" => Some("mpeg"),
        "video/mpg" => Some("mpg"),
        "video/x-ms-wmv" => Some("wmv"),
        "video/3gpp" => Some("three_gp"),
        _ => None,
    }
}

fn document_format(mime: &str) -> Option<&'static str> {
    match mime {
        "application/pdf" => Some("pdf"),
        "text/csv" => Some("csv"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "text/html" => Some("html"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        _ => None,
    }
}

fn document_name(filename: Option<&str>, names: &mut HashSet<String>) -> String {
    let raw = filename.unwrap_or_default();
    let without_extension = match raw.rfind('.') {
        Some(index) if !raw[index..].contains('/') => &raw[..index],
        _ => raw,
    };
    let replaced: String = without_extension
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric()
                || matches!(character, ' ' | '(' | ')' | '[' | ']' | '-')
            {
                character
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(200).collect();
    let base = truncated.trim();
    let base = if base.is_empty() { "document" } else { base };
    let mut name = base.to_string();
    let mut index = 2usize;
    while names.contains(&name) {
        let suffix = format!(" {index}");
        let max_base = 200usize.saturating_sub(suffix.len());
        let head: String = base.chars().take(max_base).collect();
        name = format!("{}{}", head.trim_end(), suffix);
        index += 1;
    }
    names.insert(name.clone());
    name
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
}

fn lower_media(
    image: &ImagePart,
    filename: Option<&str>,
    document_names: &mut HashSet<String>,
) -> Result<(Vec<Value>, MediaKind), ProviderError> {
    let mime_original = crate::image_effective_mime(image)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mime = mime_original.to_ascii_lowercase();
    if image_format(&mime).is_some() {
        let bytes = decode_inline_media(image)?;
        let format = image_format(&mime).unwrap();
        return Ok((
            vec![json!({"image": {"format": format, "source": {"bytes": bytes}}})],
            MediaKind::Image,
        ));
    }
    if mime.starts_with("image/") {
        return Err(invalid_request(format!(
            "Bedrock Converse does not support image media type {mime_original}"
        )));
    }
    let audio_mime = mime.split(';').next().unwrap_or_default().trim();
    if let Some(format) = audio_format(audio_mime) {
        let source = media_source(image)?;
        return Ok((
            vec![json!({"audio": {"format": format, "source": source}})],
            MediaKind::Audio,
        ));
    }
    if let Some(format) = video_format(&mime) {
        let source = media_source(image)?;
        return Ok((
            vec![json!({"video": {"format": format, "source": source}})],
            MediaKind::Video,
        ));
    }
    if let Some(format) = document_format(&mime) {
        let bytes = decode_inline_media(image)?;
        let name = document_name(filename, document_names);
        let mut blocks = Vec::new();
        if let Some(original) = filename
            && original != name
        {
            let original_json = serde_json::to_string(original).unwrap_or_default();
            let name_json = serde_json::to_string(&name).unwrap_or_default();
            blocks.push(json!({
                "text": format!("Attached file {original_json} has document label {name_json}.")
            }));
        }
        blocks.push(json!({
            "document": {
                "format": format,
                "name": name,
                "source": {"bytes": bytes}
            }
        }));
        return Ok((blocks, MediaKind::Document));
    }
    Err(invalid_request(format!(
        "Bedrock Converse does not support media type {mime_original}"
    )))
}

fn push_user_content(messages: &mut Vec<Value>, content: Vec<Value>) {
    if content.is_empty() {
        return;
    }
    if let Some(previous) = messages.last_mut()
        && previous.get("role").and_then(Value::as_str) == Some("user")
        && let Some(existing) = previous.get_mut("content").and_then(Value::as_array_mut)
    {
        existing.extend(content);
        return;
    }
    messages.push(json!({"role": "user", "content": content}));
}

fn user_text_block(text: &str) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({"text": text}))
}

const CLAUDE_5M_CACHE: [&str; 6] = [
    "anthropic.claude-3-5-sonnet-20241022-v2:0",
    "anthropic.claude-3-5-haiku-20241022-v1:0",
    "anthropic.claude-3-7-sonnet-20250219-v1:0",
    "anthropic.claude-sonnet-4-20250514-v1:0",
    "anthropic.claude-opus-4-20250514-v1:0",
    "anthropic.claude-opus-4-1-20250805-v1:0",
];

const LEGACY_CLAUDE: [&str; 4] = [
    "anthropic.claude-instant",
    "anthropic.claude-v1",
    "anthropic.claude-v2",
    "anthropic.claude-3-",
];

/// Positional Bedrock cache markers, mirroring upstream `bedrock-cache.ts`.
/// A model whose id does not name a cache-capable Claude release (including
/// opaque application inference profile ARNs without declared capability
/// targets) gets no markers.
struct CacheAllocator<'a> {
    supported: bool,
    ttl1h: bool,
    ttl: Option<&'a str>,
    breakpoints: Breakpoints,
}

impl<'a> CacheAllocator<'a> {
    fn new(model_id: &str, ttl: Option<&'a str>) -> Self {
        let short = CLAUDE_5M_CACHE.iter().any(|id| model_id.contains(id));
        let supported = model_id.contains("anthropic.claude-")
            && (short || !LEGACY_CLAUDE.iter().any(|id| model_id.contains(id)));
        Self {
            supported,
            ttl1h: !short,
            ttl,
            breakpoints: Breakpoints::new(crate::cache::MAX_BREAKPOINTS),
        }
    }

    fn block(&mut self) -> Option<Value> {
        if !self.supported || !self.breakpoints.take() {
            return None;
        }
        let mut point = Map::new();
        point.insert("type".to_string(), json!("default"));
        let ttl = self.ttl.filter(|ttl| *ttl != "1h" || self.ttl1h);
        if let Some(ttl) = ttl {
            point.insert("ttl".to_string(), json!(ttl));
        }
        Some(json!({"cachePoint": Value::Object(point)}))
    }

    fn dropped(&self) -> usize {
        self.breakpoints.dropped()
    }
}

pub(crate) fn build_body(input: &RequestBody<'_>) -> Result<Value, ProviderError> {
    let options = parse_native_options(input.native)?;
    let model = input.config.model.as_str();
    let policy =
        crate::cache::validate(&input.cache, "Bedrock Converse").map_err(invalid_request)?;
    let plan = crate::cache::build_plan(&input.cache, input.messages, input.tools.len());
    let mut cache = CacheAllocator::new(model, policy.ttl.as_deref());
    let metadata_key = crate::metadata_key(ProviderProtocol::BedrockConverse, input.config);
    let session_effort = input
        .effort
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("inherit"));
    let effective_effort = options
        .effort
        .clone()
        .or_else(|| session_effort.map(str::to_string));
    let high_reasoning_config = options
        .extra_fields
        .get("reasoningConfig")
        .and_then(|value| value.get("maxReasoningEffort"))
        .and_then(Value::as_str)
        == Some("high");
    let max_tokens = if is_nova2(model)
        && (effective_effort.as_deref() == Some("high") || high_reasoning_config)
    {
        None
    } else {
        input.max_output_tokens
    };

    let mut thinking = options.thinking.clone();
    if thinking.is_none() && effective_effort.is_some() && supports_adaptive_thinking(model) {
        let mut adaptive = Map::new();
        adaptive.insert("type".to_string(), json!("adaptive"));
        thinking = Some(adaptive);
    }
    if let Some(thinking) = &mut thinking
        && thinking.get("type").and_then(Value::as_str) == Some("enabled")
        && let Some(budget) = thinking.get_mut("budget_tokens")
    {
        fit_thinking_budget(budget, max_tokens);
    }
    if !is_thinking_off(thinking.as_ref()) && supports_thinking_block_binding(model) {
        let fields = thinking.get_or_insert_with(|| {
            let mut adaptive = Map::new();
            adaptive.insert("type".to_string(), json!("adaptive"));
            adaptive
        });
        fields.insert(
            "block_binding".to_string(),
            json!({"prefix_mismatch_behavior": "drop_block"}),
        );
    }
    let binding = thinking
        .as_ref()
        .is_some_and(|fields| fields.contains_key("block_binding"));

    let mut additional = options.extra_fields.clone();
    if let Some(top_k) = &options.top_k {
        additional.insert("top_k".to_string(), top_k.clone());
    }
    if let Some(thinking) = &thinking {
        additional.insert("thinking".to_string(), Value::Object(thinking.clone()));
    }
    if let Some(effort) = &effective_effort {
        for (key, value) in effort_fields(model, effort) {
            additional.insert(key, value);
        }
    }
    if binding {
        additional.insert("anthropic_beta".to_string(), json!([THINKING_BINDING_BETA]));
    }

    let tool_config = if input.tools.is_empty() {
        None
    } else {
        let mut tools: Vec<Value> = input
            .tools
            .iter()
            .filter_map(|tool| {
                let function = tool.get("function")?;
                let name = function.get("name").and_then(Value::as_str)?;
                let description = function
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input_schema = function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                let mut spec = Map::new();
                spec.insert("name".to_string(), json!(name));
                if !description.trim().is_empty() {
                    spec.insert("description".to_string(), json!(description));
                }
                spec.insert("inputSchema".to_string(), json!({"json": input_schema}));
                Some(json!({"toolSpec": Value::Object(spec)}))
            })
            .collect();
        if plan.tools
            && !tools.is_empty()
            && let Some(marker) = cache.block()
        {
            tools.push(marker);
        }
        if tools.is_empty() {
            None
        } else {
            let mut config = Map::new();
            config.insert("tools".to_string(), Value::Array(tools));
            if let Some(Some(choice)) = &options.tool_choice {
                config.insert("toolChoice".to_string(), choice.clone());
            }
            Some(Value::Object(config))
        }
    };

    let keep_tool_images_inline =
        model.contains("anthropic.claude-") || model.contains("amazon.nova-");
    let mut id_normalizer = ToolIdNormalizer::new(input.messages, model);
    let mut document_names = HashSet::new();
    let mut system: Vec<Value> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_media: Vec<Value> = Vec::new();
    let mut pending_media_kind: Option<MediaKind> = None;

    let flush_media =
        |messages: &mut Vec<Value>, pending: &mut Vec<Value>, kind: &mut Option<MediaKind>| {
            if pending.is_empty() {
                *kind = None;
                return;
            }
            if let Some(previous) = messages.last_mut()
                && previous.get("role").and_then(Value::as_str) == Some("user")
                && let Some(content) = previous.get_mut("content").and_then(Value::as_array_mut)
            {
                content.append(pending);
            }
            pending.clear();
            *kind = None;
        };

    for (index, message) in input.messages.iter().enumerate() {
        let message_mark = plan.message(index);
        if message.role != "tool" {
            flush_media(&mut messages, &mut pending_media, &mut pending_media_kind);
        }
        match message.role.as_str() {
            "system" if index == 0 => {
                let text = message.content.clone().unwrap_or_default();
                if !text.trim().is_empty() {
                    system.push(json!({"text": text}));
                    if plan.system.first().copied().unwrap_or(false)
                        && let Some(marker) = cache.block()
                    {
                        system.push(marker);
                    }
                }
            }
            "system" => {
                let text = wrap_system_update(&message.content.clone().unwrap_or_default());
                let mut blocks = vec![json!({"text": text})];
                if message_mark == MessageMark::Text
                    && let Some(marker) = cache.block()
                {
                    blocks.push(marker);
                }
                push_user_content(&mut messages, blocks);
            }
            "user" => {
                let mut content = Vec::new();
                let mut text = message.content.clone().unwrap_or_default();
                for image in &message.images {
                    if !image.note.is_empty()
                        && crate::image_effective_mime(image)
                            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
                    {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str("- ");
                        text.push_str(&image.note);
                    }
                }
                let mut text_block_index = None;
                if let Some(block) = user_text_block(&text) {
                    text_block_index = Some(content.len());
                    content.push(block);
                }
                for image in &message.images {
                    let filename = (!image.note.is_empty()
                        && crate::image_effective_mime(image)
                            .is_some_and(|mime| !mime.to_ascii_lowercase().starts_with("image/")))
                    .then_some(image.note.as_str());
                    let (blocks, _) = lower_media(image, filename, &mut document_names)?;
                    content.extend(blocks);
                }
                match message_mark {
                    MessageMark::Text => {
                        if let Some(text_index) = text_block_index
                            && let Some(marker) = cache.block()
                        {
                            content.insert(text_index + 1, marker);
                        }
                    }
                    MessageMark::Media => {
                        if !message.images.is_empty()
                            && let Some(marker) = cache.block()
                        {
                            content.push(marker);
                        }
                    }
                    _ => {}
                }
                if !content.is_empty() {
                    push_user_content(&mut messages, content);
                }
            }
            "assistant" => {
                let mut content = Vec::new();
                for part in &message.reasoning {
                    let native = part
                        .can_replay(input.config, &metadata_key)
                        .then_some(part.native.as_ref())
                        .flatten();
                    let signature = native
                        .and_then(|native| native.get("signature"))
                        .and_then(Value::as_str);
                    let redacted = native
                        .and_then(|native| native.get("redactedData"))
                        .and_then(Value::as_str);
                    if signature.is_none()
                        && let Some(redacted) = redacted
                    {
                        content.push(json!({
                            "reasoningContent": {"redactedContent": redacted}
                        }));
                        continue;
                    }
                    let Some(signature) = signature else {
                        continue;
                    };
                    if signature.trim().is_empty() {
                        continue;
                    }
                    content.push(json!({
                        "reasoningContent": {
                            "reasoningText": {"text": part.text, "signature": signature}
                        }
                    }));
                }
                let mut text_block_index = None;
                if let Some(text) = message.content.as_deref()
                    && let Some(block) = user_text_block(text)
                {
                    text_block_index = Some(content.len());
                    content.push(block);
                }
                let mut last_tool_index = None;
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let arguments = call.function.arguments.trim();
                        let input_value = if arguments.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))
                        };
                        let input_value = remove_empty_tool_input_keys(&input_value);
                        let id = id_normalizer.normalize(&call.id);
                        last_tool_index = Some(content.len());
                        content.push(json!({
                            "toolUse": {
                                "toolUseId": id,
                                "name": normalize_tool_name(&call.function.name),
                                "input": input_value
                            }
                        }));
                    }
                }
                match message_mark {
                    MessageMark::Text => {
                        if let Some(text_index) = text_block_index
                            && let Some(marker) = cache.block()
                        {
                            content.insert(text_index + 1, marker);
                        }
                    }
                    MessageMark::Tool => {
                        if let Some(tool_index) = last_tool_index
                            && let Some(marker) = cache.block()
                        {
                            content.insert(tool_index + 1, marker);
                        }
                    }
                    _ => {}
                }
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
            }
            "tool" => {
                let raw_id = message.tool_call_id.as_deref().unwrap_or_default();
                let id = id_normalizer.normalize(raw_id);
                let text = message.content.clone().unwrap_or_default();
                let mut result_content: Vec<Value> = Vec::new();
                let mut hoisted_any = false;
                if !text.is_empty() || message.images.is_empty() {
                    let text = if text.is_empty() {
                        "(no tool output)".to_string()
                    } else {
                        text
                    };
                    result_content.push(json!({"text": text}));
                }
                for image in &message.images {
                    let (blocks, kind) = lower_media(image, None, &mut document_names)?;
                    for block in blocks {
                        let is_media = block.get("image").is_some()
                            || block.get("audio").is_some()
                            || block.get("video").is_some();
                        if is_media && matches!(kind, MediaKind::Audio | MediaKind::Video)
                            || (kind == MediaKind::Image && !keep_tool_images_inline)
                        {
                            pending_media.push(block);
                            hoisted_any = true;
                            pending_media_kind = Some(match pending_media_kind {
                                Some(MediaKind::Audio) => MediaKind::Audio,
                                Some(MediaKind::Video) => MediaKind::Video,
                                _ => kind,
                            });
                        } else {
                            result_content.push(block);
                        }
                    }
                }
                if result_content.is_empty() && hoisted_any {
                    let placeholder = match pending_media_kind {
                        Some(MediaKind::Audio) => "Audio retrieved.",
                        Some(MediaKind::Video) => "Video retrieved.",
                        _ => "See attached image.",
                    };
                    result_content.push(json!({"text": placeholder}));
                }
                let mut blocks = vec![json!({
                    "toolResult": {
                        "toolUseId": id,
                        "content": result_content,
                        "status": "success"
                    }
                })];
                if message_mark == MessageMark::Tool
                    && let Some(marker) = cache.block()
                {
                    blocks.push(marker);
                }
                push_user_content(&mut messages, blocks);
            }
            _ => {}
        }
    }
    flush_media(&mut messages, &mut pending_media, &mut pending_media_kind);
    let _ = cache.dropped();

    let mut body = Map::new();
    body.insert("modelId".to_string(), json!(model));
    body.insert("messages".to_string(), Value::Array(messages));
    if !system.is_empty() {
        body.insert("system".to_string(), Value::Array(system));
    }
    let mut inference = Map::new();
    if let Some(max_tokens) = max_tokens {
        inference.insert("maxTokens".to_string(), json!(max_tokens));
    }
    let temperature =
        if input.temperature.fract() == 0.0 && input.temperature.abs() <= 9_007_199_254_740_992.0 {
            json!(input.temperature as i64)
        } else {
            json!(input.temperature)
        };
    inference.insert("temperature".to_string(), temperature);
    if let Some(top_p) = options.top_p {
        let top_p = if top_p.fract() == 0.0 && top_p.abs() <= 9_007_199_254_740_992.0 {
            json!(top_p as i64)
        } else {
            json!(top_p)
        };
        inference.insert("topP".to_string(), top_p);
    }
    if !options.stop.is_empty() {
        inference.insert("stopSequences".to_string(), json!(options.stop));
    }
    body.insert("inferenceConfig".to_string(), Value::Object(inference));
    if let Some(tool_config) = tool_config {
        body.insert("toolConfig".to_string(), tool_config);
    }
    if !additional.is_empty() {
        body.insert(
            "additionalModelRequestFields".to_string(),
            Value::Object(additional),
        );
    }
    if let Some(service_tier) = options.service_tier {
        body.insert("serviceTier".to_string(), json!({"type": service_tier}));
    }
    if let Some(guardrail) = options.guardrail {
        body.insert("guardrailConfig".to_string(), guardrail);
    }
    if let Some(format) = options.output_format {
        let mut schema = Map::new();
        schema.insert("schema".to_string(), json!(js_json(&format.schema)));
        if let Some(name) = format.name {
            schema.insert("name".to_string(), json!(name));
        }
        if let Some(description) = format.description {
            schema.insert("description".to_string(), json!(description));
        }
        body.insert(
            "outputConfig".to_string(),
            json!({
                "textFormat": {
                    "type": format.kind,
                    "structure": {"jsonSchema": Value::Object(schema)}
                }
            }),
        );
    }
    if let Some(request_metadata) = options.request_metadata {
        body.insert("requestMetadata".to_string(), request_metadata);
    }
    Ok(Value::Object(body))
}

// =============================================================================
// AWS event-stream framing
// =============================================================================

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn prelude_crc_error(detail: &str) -> ProviderError {
    stream_error(format!(
        "Failed to decode Bedrock Converse event-stream frame: {detail}"
    ))
}

#[derive(Debug, Clone)]
pub(crate) struct EventStreamFrame {
    pub message_type: String,
    pub event_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub payload: Vec<u8>,
}

fn decode_headers(bytes: &[u8]) -> Result<Vec<(String, String)>, ProviderError> {
    let mut headers = Vec::new();
    let mut position = 0usize;
    while position < bytes.len() {
        let name_len = bytes[position] as usize;
        position += 1;
        if position + name_len > bytes.len() {
            return Err(prelude_crc_error("truncated header name"));
        }
        let name = std::str::from_utf8(&bytes[position..position + name_len])
            .map_err(|_| prelude_crc_error("invalid header name UTF-8"))?
            .to_string();
        position += name_len;
        if position >= bytes.len() {
            return Err(prelude_crc_error("truncated header type"));
        }
        let header_type = bytes[position];
        position += 1;
        let value = match header_type {
            0 => Some("true".to_string()),
            1 => Some("false".to_string()),
            2 => {
                if position + 1 > bytes.len() {
                    return Err(prelude_crc_error("truncated byte header"));
                }
                let value = bytes[position] as i8;
                position += 1;
                Some(value.to_string())
            }
            3 => {
                if position + 2 > bytes.len() {
                    return Err(prelude_crc_error("truncated short header"));
                }
                let value = i16::from_be_bytes([bytes[position], bytes[position + 1]]);
                position += 2;
                Some(value.to_string())
            }
            4 => {
                if position + 4 > bytes.len() {
                    return Err(prelude_crc_error("truncated int header"));
                }
                let value = i32::from_be_bytes([
                    bytes[position],
                    bytes[position + 1],
                    bytes[position + 2],
                    bytes[position + 3],
                ]);
                position += 4;
                Some(value.to_string())
            }
            5 => {
                if position + 8 > bytes.len() {
                    return Err(prelude_crc_error("truncated long header"));
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[position..position + 8]);
                position += 8;
                Some(i64::from_be_bytes(raw).to_string())
            }
            6 => {
                if position + 2 > bytes.len() {
                    return Err(prelude_crc_error("truncated byte-array header"));
                }
                let len = u16::from_be_bytes([bytes[position], bytes[position + 1]]) as usize;
                position += 2;
                if position + len > bytes.len() {
                    return Err(prelude_crc_error("truncated byte-array header value"));
                }
                position += len;
                None
            }
            7 => {
                if position + 2 > bytes.len() {
                    return Err(prelude_crc_error("truncated string header"));
                }
                let len = u16::from_be_bytes([bytes[position], bytes[position + 1]]) as usize;
                position += 2;
                if position + len > bytes.len() {
                    return Err(prelude_crc_error("truncated string header value"));
                }
                let value = std::str::from_utf8(&bytes[position..position + len])
                    .map_err(|_| prelude_crc_error("invalid string header UTF-8"))?
                    .to_string();
                position += len;
                Some(value)
            }
            8 => {
                if position + 8 > bytes.len() {
                    return Err(prelude_crc_error("truncated timestamp header"));
                }
                position += 8;
                None
            }
            9 => {
                if position + 16 > bytes.len() {
                    return Err(prelude_crc_error("truncated uuid header"));
                }
                position += 16;
                None
            }
            other => {
                return Err(prelude_crc_error(&format!(
                    "unknown header value type {other}"
                )));
            }
        };
        if let Some(value) = value {
            headers.push((name, value));
        }
    }
    Ok(headers)
}

fn decode_frame(frame: &[u8]) -> Result<EventStreamFrame, ProviderError> {
    if frame.len() < 16 {
        return Err(prelude_crc_error("frame is shorter than the minimum size"));
    }
    let total_length = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    let headers_length = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
    if total_length != frame.len() {
        return Err(prelude_crc_error("frame total length mismatch"));
    }
    let expected_prelude_crc = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
    if crc32_ieee(&frame[..8]) != expected_prelude_crc {
        return Err(prelude_crc_error("prelude CRC mismatch"));
    }
    let headers_end = 12usize
        .checked_add(headers_length)
        .ok_or_else(|| prelude_crc_error("headers length overflow"))?;
    if headers_end + 4 > frame.len() {
        return Err(prelude_crc_error("headers exceed frame length"));
    }
    let expected_message_crc =
        u32::from_be_bytes(frame[frame.len() - 4..].try_into().unwrap_or([0; 4]));
    if crc32_ieee(&frame[..frame.len() - 4]) != expected_message_crc {
        return Err(prelude_crc_error("message CRC mismatch"));
    }
    let headers = decode_headers(&frame[12..headers_end])?;
    let header_map: HashMap<&str, &str> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let message_type = header_map
        .get(":message-type")
        .copied()
        .unwrap_or_default()
        .to_string();
    let event_type = match message_type.as_str() {
        "event" => header_map.get(":event-type").copied().map(str::to_string),
        "exception" => header_map
            .get(":exception-type")
            .copied()
            .map(str::to_string),
        _ => None,
    };
    let error_code = header_map.get(":error-code").copied().map(str::to_string);
    let error_message = header_map
        .get(":error-message")
        .copied()
        .map(str::to_string);
    Ok(EventStreamFrame {
        message_type,
        event_type,
        error_code,
        error_message,
        payload: frame[headers_end..frame.len() - 4].to_vec(),
    })
}

#[derive(Default)]
pub(crate) struct EventStreamDecoder {
    buffer: Vec<u8>,
}

impl EventStreamDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamFrame>, ProviderError> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut offset = 0usize;
        loop {
            let remaining = &self.buffer[offset..];
            if remaining.len() < 4 {
                break;
            }
            let total_length =
                u32::from_be_bytes([remaining[0], remaining[1], remaining[2], remaining[3]])
                    as usize;
            if total_length < 16 {
                return Err(prelude_crc_error("frame total length is below minimum"));
            }
            if remaining.len() < total_length {
                break;
            }
            frames.push(decode_frame(&remaining[..total_length])?);
            offset += total_length;
        }
        if offset > 0 {
            self.buffer.drain(..offset);
        }
        Ok(frames)
    }

    pub(crate) fn finish(&mut self) -> Result<(), ProviderError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let remaining = self.buffer.len();
        self.buffer.clear();
        Err(stream_error(format!(
            "Incomplete Bedrock Converse event-stream frame: {remaining} buffered bytes remain at end of stream"
        )))
    }
}

// =============================================================================
// Stream parsing
// =============================================================================

#[derive(Clone, Debug)]
enum Block {
    Text,
    Reasoning,
    Tool {
        id: String,
        name: String,
        raw: String,
    },
}

#[derive(Clone, Debug)]
struct Finish {
    reason: String,
}

pub(crate) struct BedrockStreamParser {
    metadata_key: String,
    blocks: BTreeMap<u64, Block>,
    reasoning_signatures: BTreeMap<u64, String>,
    reasoning_redacted: BTreeMap<u64, Vec<u8>>,
    reasoning_data: BTreeMap<u64, String>,
    finish: Option<Finish>,
    usage: Option<Value>,
    has_tool_calls: bool,
    finished: bool,
}

impl BedrockStreamParser {
    pub(crate) fn new(metadata_key: impl Into<String>) -> Self {
        Self {
            metadata_key: metadata_key.into(),
            blocks: BTreeMap::new(),
            reasoning_signatures: BTreeMap::new(),
            reasoning_redacted: BTreeMap::new(),
            reasoning_data: BTreeMap::new(),
            finish: None,
            usage: None,
            has_tool_calls: false,
            finished: false,
        }
    }

    fn native_meta(&self, metadata: Value) -> Value {
        json!({ self.metadata_key.clone(): metadata })
    }

    fn reasoning_end_native(&self, index: u64) -> Option<Value> {
        if let Some(signature) = self.reasoning_signatures.get(&index)
            && !signature.trim().is_empty()
        {
            return Some(self.native_meta(json!({"signature": signature})));
        }
        if let Some(bytes) = self.reasoning_redacted.get(&index) {
            return Some(self.native_meta(json!({
                "redactedData": base64::engine::general_purpose::STANDARD.encode(bytes)
            })));
        }
        if let Some(data) = self.reasoning_data.get(&index) {
            return Some(self.native_meta(json!({"redactedData": data})));
        }
        None
    }

    fn parse_payload(&self, frame: &EventStreamFrame) -> Result<Value, ProviderError> {
        if frame.payload.is_empty() {
            return Ok(json!({}));
        }
        let text = std::str::from_utf8(&frame.payload).map_err(|error| {
            stream_error(format!(
                "Failed to parse Bedrock Converse event-stream payload: {error}"
            ))
        })?;
        let mut value: Value = serde_json::from_str(text).map_err(|error| {
            stream_error(format!(
                "Failed to parse Bedrock Converse event-stream payload: {error}"
            ))
        })?;
        if let Some(object) = value.as_object_mut() {
            object.remove("p");
        }
        Ok(value)
    }

    fn exception_error(&self, exception_type: &str, payload: &Value) -> ProviderError {
        let details = payload.as_object();
        let message = details
            .and_then(|details| details.get("message"))
            .and_then(Value::as_str)
            .or_else(|| {
                details
                    .and_then(|details| details.get("originalMessage"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("Bedrock Converse stream error")
            .to_string();
        let original_status = details
            .and_then(|details| details.get("originalStatusCode"))
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok());
        let status = original_status.or_else(|| {
            let lowered = exception_type.to_ascii_lowercase();
            if lowered.contains("throttl") {
                Some(429)
            } else if lowered.contains("validation") {
                Some(400)
            } else {
                None
            }
        });
        match status {
            Some(status) => ProviderError::HttpStatus {
                status,
                body: message,
                retry_after: None,
                retryable: None,
            },
            None => ProviderError::Stream {
                message,
                retry_after: None,
            },
        }
    }

    fn ensure_reasoning_start(
        &mut self,
        index: u64,
        native: Option<Value>,
        events: &mut Vec<ProviderEvent>,
    ) {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.blocks.entry(index) {
            entry.insert(Block::Reasoning);
            events.push(ProviderEvent::ReasoningStart { native });
        }
    }

    fn on_content_block_start(
        &mut self,
        object: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(start) = object.get("start").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let Some(tool_use) = start.get("toolUse").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let Some(index) = object.get("contentBlockIndex").and_then(Value::as_u64) else {
            return Err(stream_error(
                "Bedrock Converse contentBlockStart is missing contentBlockIndex",
            ));
        };
        let id = tool_use
            .get("toolUseId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let name = tool_use
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.blocks.insert(
            index,
            Block::Tool {
                id: id.clone(),
                name: name.clone(),
                raw: String::new(),
            },
        );
        Ok(vec![ProviderEvent::ToolCall {
            index: index as usize,
            id: Some(id),
            name: Some(name),
            arguments: None,
            provider_executed: false,
        }])
    }

    fn on_content_block_delta(
        &mut self,
        object: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(index) = object.get("contentBlockIndex").and_then(Value::as_u64) else {
            return Err(stream_error(
                "Bedrock Converse contentBlockDelta is missing contentBlockIndex",
            ));
        };
        let Some(delta) = object.get("delta").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        if let Some(text) = delta.get("text") {
            let Some(text) = text.as_str() else {
                return Err(stream_error("Invalid Bedrock Converse text delta"));
            };
            if text.is_empty() {
                return Ok(Vec::new());
            }
            if !matches!(self.blocks.get(&index), Some(Block::Text)) {
                self.blocks.insert(index, Block::Text);
                events.push(ProviderEvent::TextStart { native: None });
            }
            events.push(ProviderEvent::Text(text.to_string()));
            return Ok(events);
        }
        if let Some(reasoning) = delta.get("reasoningContent") {
            let Some(reasoning) = reasoning.as_object() else {
                return Err(stream_error(
                    "Invalid Bedrock Converse reasoningContent delta",
                ));
            };
            let redacted_chunk = match reasoning.get("redactedContent") {
                None => None,
                Some(Value::String(encoded)) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| {
                            stream_error(
                                "Bedrock Converse reasoningContent.redactedContent contains invalid base64 data",
                            )
                        })?;
                    Some(bytes)
                }
                Some(_) => {
                    return Err(stream_error(
                        "Bedrock Converse reasoningContent.redactedContent must be a string",
                    ));
                }
            };
            let signature = reasoning
                .get("signature")
                .and_then(Value::as_str)
                .filter(|signature| !signature.is_empty());
            let data = reasoning.get("data").and_then(Value::as_str);
            let text = match reasoning.get("text") {
                None => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err(stream_error(
                        "Invalid Bedrock Converse reasoningContent text",
                    ));
                }
            };
            if let Some(signature) = signature {
                self.reasoning_signatures
                    .insert(index, signature.to_string());
            }
            let has_redacted_chunk = redacted_chunk.is_some();
            if let Some(chunk) = redacted_chunk {
                self.reasoning_redacted
                    .entry(index)
                    .or_default()
                    .extend(chunk);
            } else if let Some(data) = data {
                self.reasoning_redacted.remove(&index);
                self.reasoning_data.insert(index, data.to_string());
            }
            let metadata = if let Some(signature) = signature {
                Some(json!({"signature": signature}))
            } else if !has_redacted_chunk && data.is_some() {
                Some(json!({"redactedData": data.unwrap_or_default()}))
            } else {
                None
            };
            if text.is_some() || metadata.is_some() {
                let native = if self.blocks.contains_key(&index) {
                    None
                } else {
                    metadata.clone()
                };
                self.ensure_reasoning_start(index, native, &mut events);
                if let Some(text) = text
                    && !text.is_empty()
                {
                    events.push(ProviderEvent::Reasoning(text));
                }
            } else if has_redacted_chunk {
                self.ensure_reasoning_start(index, None, &mut events);
            }
            return Ok(events);
        }
        if let Some(tool_use) = delta.get("toolUse") {
            let Some(tool_use) = tool_use.as_object() else {
                return Err(stream_error("Invalid Bedrock Converse toolUse delta"));
            };
            let input = match tool_use.get("input") {
                None => "",
                Some(Value::String(input)) => input.as_str(),
                Some(_) => {
                    return Err(stream_error(
                        "Bedrock Converse toolUse.input must be a string",
                    ));
                }
            };
            let Some(Block::Tool { raw, .. }) = self.blocks.get_mut(&index) else {
                return Ok(Vec::new());
            };
            if input.is_empty() {
                return Ok(Vec::new());
            }
            raw.push_str(input);
            events.push(ProviderEvent::ToolCall {
                index: index as usize,
                id: None,
                name: None,
                arguments: Some(input.to_string()),
                provider_executed: false,
            });
            return Ok(events);
        }
        Ok(events)
    }

    fn on_content_block_stop(
        &mut self,
        object: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(index) = object.get("contentBlockIndex").and_then(Value::as_u64) else {
            return Err(stream_error(
                "Bedrock Converse contentBlockStop is missing contentBlockIndex",
            ));
        };
        let Some(block) = self.blocks.remove(&index) else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        match block {
            Block::Text => {
                events.push(ProviderEvent::TextEnd {
                    native: None,
                    text: None,
                });
            }
            Block::Reasoning => {
                let native = self.reasoning_end_native(index);
                self.reasoning_signatures.remove(&index);
                self.reasoning_redacted.remove(&index);
                self.reasoning_data.remove(&index);
                events.push(ProviderEvent::ReasoningEnd { native, text: None });
            }
            Block::Tool { id, name, raw } => {
                let arguments = if raw.is_empty() {
                    "{}".to_string()
                } else {
                    raw
                };
                self.has_tool_calls = true;
                events.push(ProviderEvent::ToolCallFinal {
                    index: index as usize,
                    id: Some(id),
                    name: Some(name),
                    arguments,
                    header: None,
                    provider_executed: false,
                });
            }
        }
        Ok(events)
    }

    pub(crate) fn parse_frame(
        &mut self,
        frame: &EventStreamFrame,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        if frame.message_type == "error" {
            let code = frame.error_code.as_deref().unwrap_or_default();
            let message = frame.error_message.as_deref().unwrap_or_default();
            let message = match (code.is_empty(), message.is_empty()) {
                (true, true) => "Bedrock Converse event-stream error".to_string(),
                (false, true) => code.to_string(),
                (true, false) => message.to_string(),
                (false, false) => format!("{code}: {message}"),
            };
            return Err(ProviderError::Stream {
                message,
                retry_after: None,
            });
        }
        if frame.message_type == "exception" {
            let exception_type = frame.event_type.as_deref().unwrap_or_default();
            let payload = self.parse_payload(frame)?;
            return Err(self.exception_error(exception_type, &payload));
        }
        if frame.message_type != "event" {
            return Ok(Vec::new());
        }
        let Some(event_type) = frame.event_type.as_deref() else {
            return Ok(Vec::new());
        };
        if frame.payload.is_empty() {
            return Ok(Vec::new());
        }
        let payload = self.parse_payload(frame)?;
        let object = payload
            .as_object()
            .ok_or_else(|| stream_error("Failed to parse Bedrock Converse event-stream payload"))?;
        match event_type {
            "messageStart" => Ok(Vec::new()),
            "contentBlockStart" => self.on_content_block_start(object),
            "contentBlockDelta" => self.on_content_block_delta(object),
            "contentBlockStop" => self.on_content_block_stop(object),
            "messageStop" => {
                let Some(reason) = object.get("stopReason").and_then(Value::as_str) else {
                    return Err(stream_error(
                        "Bedrock Converse messageStop is missing stopReason",
                    ));
                };
                if matches!(reason, "malformed_model_output" | "malformed_tool_use") {
                    return Err(stream_error(format!(
                        "Bedrock Converse stopped with {reason}"
                    )));
                }
                self.finish = Some(Finish {
                    reason: map_finish_reason(reason).to_string(),
                });
                Ok(Vec::new())
            }
            "metadata" => {
                if let Some(usage) = object.get("usage").filter(|usage| !usage.is_null()) {
                    if !usage.is_object() {
                        return Err(stream_error("Invalid Bedrock Converse metadata usage"));
                    }
                    self.usage = Some(usage.clone());
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<ProviderEvent> {
        if self.finished {
            return Vec::new();
        }
        let Some(finish) = self.finish.clone() else {
            return Vec::new();
        };
        self.finished = true;
        let mut events = Vec::new();
        let blocks = std::mem::take(&mut self.blocks);
        for (index, block) in blocks {
            match block {
                Block::Text => events.push(ProviderEvent::TextEnd {
                    native: None,
                    text: None,
                }),
                Block::Reasoning => {
                    let native = self.reasoning_end_native(index);
                    events.push(ProviderEvent::ReasoningEnd { native, text: None });
                }
                Block::Tool { .. } => {}
            }
        }
        self.reasoning_signatures.clear();
        self.reasoning_redacted.clear();
        self.reasoning_data.clear();
        if let Some(usage) = self.usage.take() {
            events.push(ProviderEvent::Usage(parse_usage(&usage)));
        }
        let reason = if finish.reason == "stop" && self.has_tool_calls {
            "tool-calls".to_string()
        } else {
            finish.reason
        };
        events.push(ProviderEvent::Done {
            finish_reason: Some(reason),
        });
        events
    }
}

fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" | "model_context_window_exceeded" => "length",
        "tool_use" => "tool-calls",
        "content_filtered" | "guardrail_intervened" => "content-filter",
        _ => "unknown",
    }
}

fn parse_usage(usage: &Value) -> Usage {
    let tokens = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let non_cached = tokens("inputTokens");
    let cache_read = tokens("cacheReadInputTokens");
    let cache_write = tokens("cacheWriteInputTokens");
    let input_tokens = non_cached
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    let output_tokens = tokens("outputTokens");
    let total_tokens = usage
        .get("totalTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    Usage {
        context_tokens: None,
        input_tokens,
        cached_tokens: cache_read,
        cache_write_tokens: cache_write,
        output_tokens,
        reasoning_tokens: 0,
        total_tokens,
        cost: 0.0,
        cost_from_provider: false,
        cache_ttl: None,
    }
}

#[cfg(test)]
fn encode_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut header_bytes = Vec::new();
    for (name, value) in headers {
        header_bytes.push(name.len() as u8);
        header_bytes.extend_from_slice(name.as_bytes());
        header_bytes.push(7);
        header_bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(value.as_bytes());
    }
    let total = 12 + header_bytes.len() + payload.len() + 4;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    let prelude_crc = crc32_ieee(&frame[..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(payload);
    let message_crc = crc32_ieee(&frame);
    frame.extend_from_slice(&message_crc.to_be_bytes());
    frame
}

#[cfg(test)]
fn event_frame(event_type: &str, payload: &Value) -> Vec<u8> {
    encode_frame(
        &[
            (":message-type", "event"),
            (":event-type", event_type),
            (":content-type", "application/json"),
        ],
        payload.to_string().as_bytes(),
    )
}

#[cfg(test)]
fn exception_frame(exception_type: &str, payload: &Value) -> Vec<u8> {
    encode_frame(
        &[
            (":message-type", "exception"),
            (":exception-type", exception_type),
            (":content-type", "application/json"),
        ],
        payload.to_string().as_bytes(),
    )
}

#[cfg(test)]
fn error_frame(code: &str, message: &str) -> Vec<u8> {
    encode_frame(
        &[
            (":message-type", "error"),
            (":error-code", code),
            (":error-message", message),
        ],
        b"",
    )
}

#[cfg(test)]
fn concat_frames(frames: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    frames.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_util::StreamExt;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{FunctionCall, ImagePart, Provider, ProviderSession, ReasoningPart, ToolCall};

    fn test_config(model: &str) -> ProviderConfig {
        ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: "test-bearer".to_string(),
            model: model.to_string(),
        }
    }

    fn build(
        config: &ProviderConfig,
        messages: &[ChatMessage],
        tools: &[Value],
        effort: Option<&str>,
        max_tokens: Option<u64>,
        native: Option<&Value>,
    ) -> Result<Value, ProviderError> {
        build_body(&RequestBody {
            config,
            messages,
            tools,
            temperature: 0.0,
            effort,
            max_output_tokens: max_tokens,
            native,
            cache: CacheSetting::None,
        })
    }

    fn data_url(mime: &str, bytes: &[u8]) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        format!("data:{mime};base64,{encoded}")
    }

    fn b64_url(mime: &str, encoded: &str) -> String {
        format!("data:{mime};base64,{encoded}")
    }

    fn read_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"file_path": {"type": "string"}},
                    "required": ["file_path"]
                }
            }
        })
    }

    #[test]
    fn lowers_basic_request_and_system_inference_config() {
        let config = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let body = build(
            &config,
            &[
                ChatMessage::system("You are concise."),
                ChatMessage::user("Say hello."),
            ],
            &[],
            None,
            Some(64),
            None,
        )
        .unwrap();
        assert_eq!(
            body,
            json!({
                "modelId": "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                "system": [{"text": "You are concise."}],
                "messages": [{"role": "user", "content": [{"text": "Say hello."}]}],
                "inferenceConfig": {"maxTokens": 64, "temperature": 0}
            })
        );

        let empty = build(
            &config,
            &[ChatMessage::system(" \t\n"), ChatMessage::user("hello")],
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        assert!(empty.get("system").is_none(), "{empty}");
        assert!(
            empty.get("additionalModelRequestFields").is_none(),
            "{empty}"
        );
        assert_eq!(empty["inferenceConfig"], json!({"temperature": 0}));
    }

    #[test]
    fn lowers_system_updates_in_order_and_merges_user_turns() {
        let config = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let body = build(
            &config,
            &[
                ChatMessage::user("Before."),
                ChatMessage::system("Update."),
                ChatMessage::assistant("After."),
            ],
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "user",
                    "content": [
                        {"text": "Before."},
                        {"text": "<system-update>\nUpdate.\n</system-update>"}
                    ]
                },
                {"role": "assistant", "content": [{"text": "After."}]}
            ])
        );
    }

    #[test]
    fn lowers_tool_config_calls_and_results() {
        let config = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let blank_tool = json!({
            "type": "function",
            "function": {
                "name": "lookup",
                "description": " \t\r\n",
                "parameters": {"type": "object"}
            }
        });
        let body = build(
            &config,
            &[ChatMessage::user("hi")],
            &[read_tool(), blank_tool],
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"],
            json!({
                "name": "read",
                "description": "Read a file",
                "inputSchema": {
                    "json": {
                        "type": "object",
                        "properties": {"file_path": {"type": "string"}},
                        "required": ["file_path"]
                    }
                }
            })
        );
        assert_eq!(
            body["toolConfig"]["tools"][1]["toolSpec"],
            json!({
                "name": "lookup",
                "inputSchema": {"json": {"type": "object"}}
            })
        );
        assert!(body["toolConfig"].get("toolChoice").is_none());

        let messages = vec![
            ChatMessage::user("What is the weather?"),
            ChatMessage::assistant_tool_calls(
                None,
                vec![
                    ToolCall {
                        id: "tool_1".to_string(),
                        kind: "function".to_string(),
                        function: FunctionCall {
                            name: "browser.tabs.open".to_string(),
                            arguments: r#"{"query":"weather","nested":{"":"drop"},"":"root"}"#
                                .to_string(),
                        },
                        custom_header: None,
                        native: None,
                        provider_executed: false,
                        hosted_result: None,
                    },
                    ToolCall::function("tool_2", "lookup", "{}"),
                ],
            ),
            ChatMessage::tool("tool_1", "sunny"),
            ChatMessage::tool("tool_2", ""),
        ];
        let body = build(&config, &messages, &[read_tool()], None, None, None).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"text": "What is the weather?"}]},
                {
                    "role": "assistant",
                    "content": [
                        {
                            "toolUse": {
                                "toolUseId": "tool_1",
                                "name": "browser_tabs_open",
                                "input": {"query": "weather", "nested": {}}
                            }
                        },
                        {
                            "toolUse": {
                                "toolUseId": "tool_2",
                                "name": "lookup",
                                "input": {}
                            }
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "toolResult": {
                                "toolUseId": "tool_1",
                                "content": [{"text": "sunny"}],
                                "status": "success"
                            }
                        },
                        {
                            "toolResult": {
                                "toolUseId": "tool_2",
                                "content": [{"text": "(no tool output)"}],
                                "status": "success"
                            }
                        }
                    ]
                }
            ])
        );
    }

    #[test]
    fn normalizes_tool_names_and_mistral_ids() {
        assert_eq!(
            normalize_tool_name("browser.tabs.open"),
            "browser_tabs_open"
        );
        assert_eq!(normalize_tool_name("$lookup"), "_lookup");
        assert_eq!(normalize_tool_name(""), "_");
        assert_eq!(normalize_tool_name("   "), "___");
        assert_eq!(normalize_tool_name(&"a".repeat(65)), "a".repeat(64));
        assert_eq!(normalize_tool_name("lookup_123-ABC"), "lookup_123-ABC");

        let config = test_config("mistral.mistral-large-2402-v1:0");
        let call_id = "call_unknown";
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function(
                    call_id,
                    "lookup",
                    r#"{"query":"weather"}"#,
                )],
            ),
            ChatMessage::tool(call_id, "sunny"),
        ];
        let body = build(&config, &messages, &[], None, None, None).unwrap();
        let call = &body["messages"][0]["content"][0]["toolUse"];
        let normalized = call["toolUseId"].as_str().unwrap();
        assert_eq!(normalized.len(), 9);
        assert!(
            normalized
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        );
        assert_eq!(
            body["messages"][1]["content"][0]["toolResult"]["toolUseId"],
            json!(normalized)
        );
    }

    #[test]
    fn replays_scoped_reasoning_blocks() {
        let model = "us.anthropic.claude-sonnet-4-5-20250929-v1:0";
        let config = test_config(model);
        let signed = ReasoningPart::new("Signed thought")
            .with_native(json!({"signature": "sig_1"}))
            .with_scope("amazon-bedrock", model, "bedrock");
        let redacted = ReasoningPart::new("")
            .with_native(json!({"redactedData": "cmVk"}))
            .with_scope("amazon-bedrock", model, "bedrock");
        let foreign = ReasoningPart::new("Foreign")
            .with_native(json!({"signature": "old"}))
            .with_scope("anthropic", model, "anthropic");
        let empty_sig = ReasoningPart::new("Empty")
            .with_native(json!({"signature": "  "}))
            .with_scope("amazon-bedrock", model, "bedrock");
        let messages = vec![
            ChatMessage::assistant("Checking")
                .with_reasoning(vec![foreign, signed, redacted, empty_sig]),
        ];
        let body = build(&config, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {
                    "reasoningContent": {
                        "reasoningText": {"text": "Signed thought", "signature": "sig_1"}
                    }
                },
                {"reasoningContent": {"redactedContent": "cmVk"}},
                {"text": "Checking"}
            ])
        );
        let only_unsigned = vec![ChatMessage::assistant("").with_reasoning(vec![
            ReasoningPart::new("Partial").with_scope("amazon-bedrock", model, "bedrock"),
        ])];
        let body = build(&config, &only_unsigned, &[], None, None, None).unwrap();
        assert_eq!(body["messages"], json!([]));
    }

    #[test]
    fn applies_effort_thinking_and_block_binding_lowering() {
        let cases = [
            (
                "us.anthropic.claude-sonnet-4-6",
                "high",
                json!({
                    "thinking": {"type": "adaptive"},
                    "output_config": {"effort": "high"}
                }),
            ),
            (
                "global.anthropic.claude-opus-5-5",
                "high",
                json!({
                    "thinking": {
                        "type": "adaptive",
                        "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                    },
                    "output_config": {"effort": "high"},
                    "anthropic_beta": ["thinking-binding-controls-2026-08-01"]
                }),
            ),
            (
                "openai.gpt-oss-120b-1:0",
                "low",
                json!({"reasoning_effort": "low"}),
            ),
            (
                "openai.gpt-5.6",
                "low",
                json!({"reasoning": {"effort": "low"}}),
            ),
            (
                "us.xai.grok-4.6",
                "low",
                json!({"reasoning": {"effort": "low"}}),
            ),
            (
                "us.amazon.nova-2-lite-v1:0",
                "medium",
                json!({"reasoningConfig": {"type": "enabled", "maxReasoningEffort": "medium"}}),
            ),
        ];
        for (model, effort, expected) in cases {
            let config = test_config(model);
            let native = json!({"effort": effort});
            let body = build(
                &config,
                &[ChatMessage::user("hi")],
                &[],
                None,
                Some(64),
                Some(&native),
            )
            .unwrap();
            assert_eq!(
                body["additionalModelRequestFields"], expected,
                "{model}: {body}"
            );
        }

        let manual = test_config("us.anthropic.claude-opus-4-5-20251101-v1:0");
        let body = build(
            &manual,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64),
            Some(&json!({"effort": "high"})),
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"output_config": {"effort": "high"}})
        );
        let body = build(
            &manual,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64),
            Some(&json!({
                "effort": "high",
                "thinking": {"type": "enabled", "budgetTokens": 1024}
            })),
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "enabled", "budget_tokens": 1024},
                "output_config": {"effort": "high"}
            })
        );

        let manual = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let body = build(
            &manual,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64_000),
            Some(&json!({"thinking": {"type": "enabled", "budgetTokens": 31_999}})),
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            json!(31_999)
        );
        let body = build(
            &manual,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(20_000),
            Some(&json!({"thinking": {"type": "enabled", "budgetTokens": 31_999}})),
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            json!(10_000)
        );
        let body = build(
            &manual,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(1_500),
            Some(&json!({"thinking": {"type": "enabled", "budgetTokens": 31_999}})),
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            json!(1_024)
        );

        let binding = test_config("global.anthropic.claude-fable-5-1");
        let body = build(&binding, &[ChatMessage::user("hi")], &[], None, None, None).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {
                    "type": "adaptive",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                },
                "anthropic_beta": ["thinking-binding-controls-2026-08-01"]
            })
        );
        let disabled = build(
            &binding,
            &[ChatMessage::user("hi")],
            &[],
            None,
            None,
            Some(&json!({"thinking": {"type": "disabled"}})),
        )
        .unwrap();
        assert_eq!(
            disabled["additionalModelRequestFields"],
            json!({"thinking": {"type": "disabled"}})
        );
        let plain = test_config("global.anthropic.claude-opus-5");
        let body = build(&plain, &[ChatMessage::user("hi")], &[], None, None, None).unwrap();
        assert!(body.get("additionalModelRequestFields").is_none(), "{body}");

        let nova = test_config("us.amazon.nova-2-lite-v1:0");
        let high = build(
            &nova,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64),
            Some(&json!({"effort": "high"})),
        )
        .unwrap();
        assert_eq!(high["inferenceConfig"], json!({"temperature": 0}));
        let low = build(
            &nova,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64),
            Some(&json!({"effort": "low"})),
        )
        .unwrap();
        assert_eq!(
            low["inferenceConfig"],
            json!({"maxTokens": 64, "temperature": 0})
        );

        let session = test_config("us.anthropic.claude-sonnet-4-6");
        let body = build(
            &session,
            &[ChatMessage::user("hi")],
            &[],
            Some("low"),
            Some(64),
            None,
        )
        .unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "low"}
            })
        );
    }

    #[test]
    fn lowers_native_options_and_rejects_malformed_values() {
        let config = test_config("us.anthropic.claude-sonnet-4-6");
        let native = json!({
            "serviceTier": "priority",
            "guardrail": {
                "identifier": "abc123",
                "version": "1",
                "trace": "enabled",
                "streamProcessingMode": "async"
            },
            "outputFormat": {
                "type": "json_schema",
                "name": "answer",
                "schema": {"type": "object", "properties": {"product": {"type": "integer"}}}
            },
            "requestMetadata": {"suite": "opencode-ai"},
            "customField": {"nested": true},
            "thinking": {"type": "adaptive", "display": "summarized"}
        });
        let body = build(
            &config,
            &[ChatMessage::user("hi")],
            &[],
            None,
            Some(64),
            Some(&native),
        )
        .unwrap();
        assert_eq!(
            body,
            json!({
                "modelId": "us.anthropic.claude-sonnet-4-6",
                "messages": [{"role": "user", "content": [{"text": "hi"}]}],
                "inferenceConfig": {"maxTokens": 64, "temperature": 0},
                "additionalModelRequestFields": {
                    "customField": {"nested": true},
                    "thinking": {"type": "adaptive", "display": "summarized"}
                },
                "serviceTier": {"type": "priority"},
                "guardrailConfig": {
                    "guardrailIdentifier": "abc123",
                    "guardrailVersion": "1",
                    "trace": "enabled",
                    "streamProcessingMode": "async"
                },
                "outputConfig": {
                    "textFormat": {
                        "type": "json_schema",
                        "structure": {
                            "jsonSchema": {
                                "schema": "{\"type\":\"object\",\"properties\":{\"product\":{\"type\":\"integer\"}}}",
                                "name": "answer"
                            }
                        }
                    }
                },
                "requestMetadata": {"suite": "opencode-ai"}
            })
        );

        for malformed in [
            json!({"thinking": {"type": "enabled"}}),
            json!({"thinking": {"type": "automatic"}}),
            json!({"serviceTier": 1}),
            json!({"guardrail": {"identifier": "a"}}),
            json!({"outputFormat": {"type": "json_schema", "schema": []}}),
            json!({"requestMetadata": {"k": 1}}),
        ] {
            assert!(
                build(
                    &config,
                    &[ChatMessage::user("hi")],
                    &[],
                    None,
                    None,
                    Some(&malformed)
                )
                .is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn lowers_user_media_and_documents() {
        let config = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let messages = vec![ChatMessage::user_with_images(
            "What is in this image?",
            vec![
                ImagePart {
                    url: b64_url("image/png", "AAAA"),
                    note: "screen".to_string(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: b64_url("image/jpg", "CCCC"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                },
            ],
        )];
        let body = build(&config, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"text": "What is in this image?\n- screen"},
                {"image": {"format": "png", "source": {"bytes": "AAAA"}}},
                {"image": {"format": "jpeg", "source": {"bytes": "CCCC"}}}
            ])
        );

        let documents = vec![ChatMessage::user_with_images(
            "Summarize",
            vec![
                ImagePart {
                    url: data_url("application/pdf", b"PDFDATA"),
                    note: "report_v1.2?.pdf".to_string(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: data_url("application/pdf", b"PDFDATA"),
                    note: "report v1 2.pdf".to_string(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: data_url("text/plain", b"Hello"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                },
            ],
        )];
        let body = build(&config, &documents, &[], None, None, None).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert!(
            content.iter().any(|block| block.get("document")
                == Some(&json!({
                    "format": "pdf",
                    "name": "report v1 2",
                    "source": {"bytes": "UERGREFUQQ=="}
                }))),
            "{content:?}"
        );
        assert!(
            content.iter().any(|block| block.get("document")
                == Some(&json!({
                    "format": "pdf",
                    "name": "report v1 2 2",
                    "source": {"bytes": "UERGREFUQQ=="}
                }))),
            "{content:?}"
        );
        assert!(
            content.iter().any(|block| block.get("document")
                == Some(&json!({
                    "format": "txt",
                    "name": "document",
                    "source": {"bytes": "SGVsbG8="}
                }))),
            "{content:?}"
        );

        let remote = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "https://example.test/image.png".to_string(),
                note: String::new(),
                mime_type: Some("image/png".to_string()),
                native: None,
            }],
        )];
        let error = build(&config, &remote, &[], None, None, None).unwrap_err();
        assert!(
            error.to_string().contains("requires inline media"),
            "{error}"
        );

        let bad_base64 = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "data:image/png;base64,not base64!".to_string(),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let error = build(&config, &bad_base64, &[], None, None, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("media data must be valid base64"),
            "{error}"
        );

        let unsupported_image = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: data_url("image/svg+xml", b"x"),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let error = build(&config, &unsupported_image, &[], None, None, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support image media type image/svg+xml"),
            "{error}"
        );

        let unsupported_doc = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: data_url("application/x-tar", b"x"),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let error = build(&config, &unsupported_doc, &[], None, None, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support media type application/x-tar"),
            "{error}"
        );
    }

    #[test]
    fn lowers_audio_video_and_tool_result_image_placement() {
        let config = test_config("mistral.voxtral-small-24b-2507");
        let messages = vec![ChatMessage::user_with_images(
            "Compare",
            vec![ImagePart {
                url: data_url("audio/x-wav", &[1, 2, 3]),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let body = build(&config, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"text": "Compare"},
                {"audio": {"format": "wav", "source": {"bytes": "AQID"}}}
            ])
        );

        let claude = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "read", "{}")],
            ),
            ChatMessage {
                role: "tool".to_string(),
                content: Some(String::new()),
                tool_calls: None,
                tool_call_id: Some("call_1".to_string()),
                name: None,
                images: vec![ImagePart {
                    url: b64_url("image/png", "AAAA"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
                reasoning: Vec::new(),
                text_native: None,
                compaction: None,
            },
        ];
        let body = build(&claude, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([{
                "toolResult": {
                    "toolUseId": "call_1",
                    "content": [{"image": {"format": "png", "source": {"bytes": "AAAA"}}}],
                    "status": "success"
                }
            }])
        );

        let gpt = test_config("global.openai.gpt-6-sol");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![
                    ToolCall::function("tool_1", "first", "{}"),
                    ToolCall::function("tool_2", "second", "{}"),
                ],
            ),
            ChatMessage {
                role: "tool".to_string(),
                content: Some(String::new()),
                tool_calls: None,
                tool_call_id: Some("tool_1".to_string()),
                name: None,
                images: vec![ImagePart {
                    url: b64_url("image/png", "AAAA"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
                reasoning: Vec::new(),
                text_native: None,
                compaction: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some("Second image.".to_string()),
                tool_calls: None,
                tool_call_id: Some("tool_2".to_string()),
                name: None,
                images: vec![ImagePart {
                    url: b64_url("image/jpeg", "BBBB"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
                reasoning: Vec::new(),
                text_native: None,
                compaction: None,
            },
        ];
        let body = build(&gpt, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {
                    "toolResult": {
                        "toolUseId": "tool_1",
                        "content": [{"text": "See attached image."}],
                        "status": "success"
                    }
                },
                {
                    "toolResult": {
                        "toolUseId": "tool_2",
                        "content": [{"text": "Second image."}],
                        "status": "success"
                    }
                },
                {"image": {"format": "png", "source": {"bytes": "AAAA"}}},
                {"image": {"format": "jpeg", "source": {"bytes": "BBBB"}}}
            ])
        );
    }

    fn parse_frames(frames: &[Vec<u8>]) -> (Vec<ProviderEvent>, Option<ProviderError>) {
        let mut decoder = EventStreamDecoder::default();
        let mut parser = BedrockStreamParser::new("bedrock");
        let mut events = Vec::new();
        let mut error = None;
        match decoder.push(&concat_frames(frames.iter().cloned())) {
            Ok(decoded) => {
                for frame in decoded {
                    match parser.parse_frame(&frame) {
                        Ok(parsed) => events.extend(parsed),
                        Err(err) => {
                            error = Some(err);
                            break;
                        }
                    }
                }
            }
            Err(err) => error = Some(err),
        }
        if error.is_none() {
            match decoder.finish() {
                Ok(()) => events.extend(parser.finish()),
                Err(err) => error = Some(err),
            }
        }
        (events, error)
    }

    #[test]
    fn parses_text_stream_usage_and_finish() {
        let frames = vec![
            event_frame("messageStart", &json!({"role": "assistant"})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"text": "Hello"}}),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"text": "!"}}),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
            event_frame(
                "metadata",
                &json!({"usage": {"inputTokens": 5, "outputTokens": 2, "totalTokens": 7}}),
            ),
        ];
        let (events, error) = parse_frames(&frames);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextStart { native: None },
                ProviderEvent::Text("Hello".to_string()),
                ProviderEvent::Text("!".to_string()),
                ProviderEvent::TextEnd {
                    native: None,
                    text: None
                },
                ProviderEvent::Usage(Usage {
                    context_tokens: None,
                    input_tokens: 5,
                    cached_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 2,
                    reasoning_tokens: 0,
                    total_tokens: 7,
                    cost: 0.0,
                    cost_from_provider: false,
                    cache_ttl: None,
                }),
                ProviderEvent::Done {
                    finish_reason: Some("stop".to_string())
                }
            ]
        );

        let cache = vec![
            event_frame("messageStop", &json!({"stopReason": "max_tokens"})),
            event_frame(
                "metadata",
                &json!({"usage": {
                    "inputTokens": 5,
                    "outputTokens": 2,
                    "totalTokens": 12,
                    "cacheReadInputTokens": 3,
                    "cacheWriteInputTokens": 2
                }}),
            ),
            event_frame("metadata", &json!({"metrics": {"latencyMs": 100}})),
        ];
        let (events, error) = parse_frames(&cache);
        assert!(error.is_none(), "{error:?}");
        let usage = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cached_tokens, 3);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.total_tokens, 12);
        let done = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { finish_reason } => finish_reason.clone(),
                _ => None,
            })
            .unwrap();
        assert_eq!(done, "length");

        for (stop, expected) in [
            ("stop_sequence", "stop"),
            ("tool_use", "tool-calls"),
            ("content_filtered", "content-filter"),
            ("guardrail_intervened", "content-filter"),
            ("model_context_window_exceeded", "length"),
            ("future_reason", "unknown"),
        ] {
            let (events, error) =
                parse_frames(&[event_frame("messageStop", &json!({"stopReason": stop}))]);
            assert!(error.is_none(), "{stop}: {error:?}");
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderEvent::Done { finish_reason: Some(reason) } if reason == expected
            )));
        }
        for malformed in ["malformed_model_output", "malformed_tool_use"] {
            let (_, error) = parse_frames(&[event_frame(
                "messageStop",
                &json!({"stopReason": malformed}),
            )]);
            let error = error.expect("malformed stop should fail");
            assert!(error.to_string().contains(malformed), "{error}");
        }
        let (events, error) = parse_frames(&[event_frame(
            "metadata",
            &json!({"usage": {"inputTokens": 5}}),
        )]);
        assert!(error.is_none());
        assert!(
            events.is_empty(),
            "metadata-only stream must not finish: {events:?}"
        );
    }

    #[test]
    fn parses_tool_calls_and_ignores_unopened_deltas() {
        let frames = vec![
            event_frame("messageStart", &json!({"role": "assistant"})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 9, "delta": {"toolUse": {"input": "{}"}}}),
            ),
            event_frame(
                "contentBlockStart",
                &json!({
                    "contentBlockIndex": 0,
                    "start": {"toolUse": {"toolUseId": "tool_1", "name": "lookup"}}
                }),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "{\"query\""}}}),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": ":\"weather\"}"}}}),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "{\"late\":true}"}}}),
            ),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
        ];
        let (events, error) = parse_frames(&frames);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCall {
                    index: 0,
                    id: Some("tool_1".to_string()),
                    name: Some("lookup".to_string()),
                    arguments: None,
                    provider_executed: false,
                },
                ProviderEvent::ToolCall {
                    index: 0,
                    id: None,
                    name: None,
                    arguments: Some("{\"query\"".to_string()),
                    provider_executed: false,
                },
                ProviderEvent::ToolCall {
                    index: 0,
                    id: None,
                    name: None,
                    arguments: Some(":\"weather\"}".to_string()),
                    provider_executed: false,
                },
                ProviderEvent::ToolCallFinal {
                    index: 0,
                    id: Some("tool_1".to_string()),
                    name: Some("lookup".to_string()),
                    arguments: "{\"query\":\"weather\"}".to_string(),
                    header: None,
                    provider_executed: false,
                },
                ProviderEvent::Done {
                    finish_reason: Some("tool-calls".to_string())
                }
            ]
        );

        let empty = vec![
            event_frame(
                "contentBlockStart",
                &json!({
                    "contentBlockIndex": 0,
                    "start": {"toolUse": {"toolUseId": "tool_1", "name": "noop"}}
                }),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
            event_frame("messageStop", &json!({"stopReason": "tool_use"})),
        ];
        let (events, error) = parse_frames(&empty);
        assert!(error.is_none());
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallFinal { arguments, ..} if arguments == "{}"
        )));
    }

    #[test]
    fn parses_reasoning_signatures_and_redacted_data() {
        let frames = vec![
            event_frame("messageStart", &json!({"role": "assistant"})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "Let me think."}}}),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sig_1"}}}),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"redactedContent": "AQ=="}}}),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"redactedContent": "AgM="}}}),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 1})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 2, "delta": {"reasoningContent": {"data": "cmVk"}}}),
            ),
            event_frame("contentBlockStop", &json!({"contentBlockIndex": 2})),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
        ];
        let (events, error) = parse_frames(&frames);
        assert!(error.is_none(), "{error:?}");
        let ends: Vec<&Option<Value>> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ReasoningEnd { native, .. } => Some(native),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                &Some(json!({"bedrock": {"signature": "sig_1"}})),
                &Some(json!({"bedrock": {"redactedData": "AQID"}})),
                &Some(json!({"bedrock": {"redactedData": "cmVk"}})),
            ]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Reasoning(text) if text == "Let me think."
        )));

        let invalid = vec![event_frame(
            "contentBlockDelta",
            &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"redactedContent": "%%=="}}}),
        )];
        let (_, error) = parse_frames(&invalid);
        let error = error.expect("invalid base64 should fail");
        assert!(
            error
                .to_string()
                .contains("reasoningContent.redactedContent contains invalid base64 data"),
            "{error}"
        );

        let no_stop = vec![
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "Think"}}}),
            ),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sig_2"}}}),
            ),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
        ];
        let (events, error) = parse_frames(&no_stop);
        assert!(error.is_none(), "{error:?}");
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::ReasoningEnd { native: Some(native), .. }
                if native == &json!({"bedrock": {"signature": "sig_2"}})
        )));
    }

    #[test]
    fn decoder_handles_split_frames_padding_and_truncation() {
        let frames = vec![
            event_frame("messageStart", &json!({"role": "assistant"})),
            event_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"text": "Hi"}, "p": "abc"}),
            ),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
            event_frame(
                "metadata",
                &json!({"usage": {"inputTokens": 5, "outputTokens": 1, "totalTokens": 6}}),
            ),
        ];
        let bytes = concat_frames(frames);
        let mut decoder = EventStreamDecoder::default();
        let mut parser = BedrockStreamParser::new("bedrock");
        let mut events = Vec::new();
        for chunk in [&bytes[..2], &bytes[2..17], &bytes[17..]] {
            if chunk.is_empty() {
                continue;
            }
            for frame in decoder.push(chunk).unwrap() {
                events.extend(parser.parse_frame(&frame).unwrap());
            }
        }
        decoder.finish().unwrap();
        events.extend(parser.finish());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Text(text) if text == "Hi"))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "stop"
        )));

        let partial = event_frame("metadata", &json!({"usage": {"inputTokens": 5}}));
        let partial = &partial[..partial.len() - 1];
        let mut decoder = EventStreamDecoder::default();
        let (events, error) = {
            let mut parser = BedrockStreamParser::new("bedrock");
            let frames = decoder
                .push(&concat_frames([
                    event_frame("messageStop", &json!({"stopReason": "end_turn"})),
                    partial.to_vec(),
                ]))
                .unwrap();
            let mut events = Vec::new();
            for frame in frames {
                events.extend(parser.parse_frame(&frame).unwrap());
            }
            let error = decoder.finish().unwrap_err();
            (events, error)
        };
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ProviderEvent::Done { .. }))
        );
        assert!(
            error
                .to_string()
                .contains(&format!("{} buffered bytes remain", partial.len())),
            "{error}"
        );

        let mut bad = event_frame("messageStop", &json!({"stopReason": "end_turn"}));
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        let mut decoder = EventStreamDecoder::default();
        let error = decoder.push(&bad).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to decode Bedrock Converse event-stream frame"),
            "{error}"
        );
    }

    #[test]
    fn classifies_error_and_exception_frames() {
        let (_, error) = parse_frames(&[error_frame("BadStream", "Stream failed")]);
        let error = error.expect("error frame");
        assert_eq!(
            match error {
                ProviderError::Stream { message, .. } => message,
                other => format!("{other:?}"),
            },
            "BadStream: Stream failed"
        );

        let throttled = exception_frame(
            "throttlingException",
            &json!({"message": "Slow down", "details": {"opaque": [1, 2]}, "trace": "outer", "p": "padding"}),
        );
        let (_, error) = parse_frames(&[throttled]);
        match error.expect("throttling") {
            ProviderError::HttpStatus { status, body, .. } => {
                assert_eq!(status, 429);
                assert_eq!(body, "Slow down");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let validation = exception_frame(
            "validationException",
            &json!({"message": "Input is too long for requested model"}),
        );
        let (_, error) = parse_frames(&[validation]);
        match error.expect("validation") {
            ProviderError::HttpStatus { status, body, .. } => {
                assert_eq!(status, 400);
                assert_eq!(body, "Input is too long for requested model");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        for (status, expected) in [(500u16, 500u16), (400, 400)] {
            let frame = exception_frame(
                "modelStreamErrorException",
                &json!({"originalMessage": "Upstream rejected request", "originalStatusCode": status}),
            );
            let (_, error) = parse_frames(&[frame]);
            match error.expect("stream error") {
                ProviderError::HttpStatus {
                    status: actual,
                    body,
                    ..
                } => {
                    assert_eq!(actual, expected);
                    assert_eq!(body, "Upstream rejected request");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }

        let unknown = vec![
            event_frame("messageStart", &json!({"role": "assistant"})),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
            exception_frame(
                "futureException",
                &json!({"message": "A future provider failure"}),
            ),
        ];
        let (_, error) = parse_frames(&unknown);
        match error.expect("unknown exception") {
            ProviderError::Stream { message, .. } => {
                assert_eq!(message, "A future provider failure");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let malformed = encode_frame(
            &[(":message-type", "event"), (":event-type", "messageStart")],
            b"{\"malformed\":",
        );
        let (_, error) = parse_frames(&[malformed]);
        assert!(
            error
                .expect("malformed payload")
                .to_string()
                .contains("Failed to parse Bedrock Converse event-stream payload")
        );

        let (_, error) = parse_frames(&[
            event_frame("futureEvent", &json!({"message": "Ignore this"})),
            event_frame("messageStop", &json!({"stopReason": "end_turn"})),
        ]);
        assert!(error.is_none());
    }

    #[tokio::test]
    async fn streams_binary_event_frames_with_bearer_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        type Captured = (String, Vec<(String, String)>, Value);
        let captured: Arc<Mutex<Captured>> =
            Arc::new(Mutex::new((String::new(), Vec::new(), Value::Null)));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let separator = [13u8, 10u8, 13, 10];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                let Some(position) = buffer
                    .windows(separator.len())
                    .position(|window| window == separator)
                else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                let mut lines = head.lines();
                let request_line = lines.next().unwrap_or_default();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
                    })
                    .collect();
                let length = headers
                    .iter()
                    .find(|(name, _)| name == "content-length")
                    .and_then(|(_, value)| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() < position + separator.len() + length {
                    continue;
                }
                let body = &buffer[position + separator.len()..position + separator.len() + length];
                *seen.lock().unwrap() = (
                    path,
                    headers,
                    serde_json::from_slice(body).unwrap_or(Value::Null),
                );
                break;
            }
            let frames = concat_frames([
                event_frame("messageStart", &json!({"role": "assistant"})),
                event_frame(
                    "contentBlockDelta",
                    &json!({"contentBlockIndex": 0, "delta": {"text": "Hi"}}),
                ),
                event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
                event_frame("messageStop", &json!({"stopReason": "end_turn"})),
                event_frame(
                    "metadata",
                    &json!({"usage": {"inputTokens": 3, "outputTokens": 1, "totalTokens": 4}}),
                ),
            ]);
            let mut response = Vec::new();
            response.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
            response.extend_from_slice(b"Content-Type: application/vnd.amazon.eventstream\r\n");
            response
                .extend_from_slice(format!("Content-Length: {}\r\n\r\n", frames.len()).as_bytes());
            response.extend_from_slice(&frames);
            let _ = socket.write_all(&response).await;
        });

        let model = "us.anthropic.claude-sonnet-4-6";
        let provider = Provider::new(ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test-bearer".to_string(),
            model: model.to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::BedrockConverse);
        let native = json!({"effort": "high"});
        let mut stream = provider
            .stream_chat_for_session(
                &[ChatMessage::user("hello")],
                &[],
                0.0,
                ProviderSession {
                    session_id: "session",
                    affinity: "affinity",
                    reasoning_effort: None,
                    max_tokens: None,
                    text_verbosity: None,
                    native: Some(&native),
                    cache_ttl: None,
                },
            )
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Text(text) if text == "Hi"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "stop"
        )));
        let (path, headers, body) = captured.lock().unwrap().clone();
        assert_eq!(
            path,
            "/model/us.anthropic.claude-sonnet-4-6/converse-stream"
        );
        assert_eq!(
            headers
                .iter()
                .find(|(name, _)| name == "authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bearer test-bearer")
        );
        assert_eq!(body["modelId"], json!(model));
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "high"}
            })
        );
    }

    static AWS_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct AwsEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl Drop for AwsEnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    fn aws_env(vars: &[(&'static str, Option<&str>)]) -> AwsEnvGuard {
        let lock = AWS_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let names = [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_CONFIG_FILE",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_ROLE_ARN",
            "AWS_ROLE_SESSION_NAME",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AWS_ENDPOINT_URL",
            "AWS_ENDPOINT_URL_STS",
            "AWS_ENDPOINT_URL_SSO",
            "AWS_STS_ENDPOINT",
            "AWS_STS_REGIONAL_ENDPOINTS",
            "AWS_EC2_METADATA_DISABLED",
            "AWS_EC2_METADATA_SERVICE_ENDPOINT",
            "AWS_METADATA_SERVICE_ENDPOINT",
            "AWS_EC2_METADATA_V1_DISABLED",
            "AWS_SSO_CACHE_DIR",
            "HOME",
            "USERPROFILE",
        ];
        let mut saved = Vec::new();
        for name in names {
            saved.push((name, std::env::var(name).ok()));
            unsafe { std::env::remove_var(name) };
        }
        for (name, value) in vars {
            if let Some(value) = value {
                unsafe { std::env::set_var(name, value) };
            }
        }
        AwsEnvGuard { _lock: lock, saved }
    }

    #[test]
    fn sigv4_signs_static_credentials_with_region_override() {
        let _env = aws_env(&[]);
        let config = ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: String::new(),
            model: "us.anthropic.claude-sonnet-4-6".to_string(),
        };
        let native = json!({
            "auth": "sigv4",
            "region": "eu-west-1",
            "credentials": {
                "region": "us-east-1",
                "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
            }
        });
        let auth = resolve_request_auth(&config, Some(&native)).unwrap();
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = auth
        else {
            panic!("expected sigv4 auth");
        };
        assert_eq!(region, "eu-west-1");
        assert_eq!(credentials.access_key_id, "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(credentials.session_token, None);
        let when = DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc);
        let url =
            "https://bedrock-runtime.test/model/us.anthropic.claude-sonnet-4-6/converse-stream";
        let signed = sign_request_headers_at(
            "POST",
            url,
            &[("content-type".to_string(), "application/json".to_string())],
            br#"{"a":1}"#,
            &credentials,
            &region,
            when,
        );
        let header = |name: &str| {
            signed
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            header("authorization"),
            Some(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260102/eu-west-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature=be2a86db76d7823772554fa249d0bcfc1737bd3a46575cf9c01382b59048c2a1"
            )
        );
        assert_eq!(header("x-amz-date"), Some("20260102T030405Z"));
        assert_eq!(
            header("x-amz-content-sha256"),
            Some("015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862")
        );
        assert_eq!(header("host"), Some("bedrock-runtime.test"));
        assert_eq!(header("x-amz-security-token"), None);

        let token_native = json!({
            "auth": "sigv4",
            "credentials": {
                "accessKeyId": "AKID",
                "secretAccessKey": "SECRET",
                "sessionToken": "session-token"
            }
        });
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth(&config, Some(&token_native)).unwrap()
        else {
            panic!("expected sigv4");
        };
        assert_eq!(region, "us-east-1");
        let signed = sign_request_headers_at(
            "POST",
            url,
            &[("content-type".to_string(), "application/json".to_string())],
            b"{}",
            &credentials,
            &region,
            when,
        );
        assert!(
            signed.iter().any(|(name, value)| {
                name == "x-amz-security-token" && value == "session-token"
            })
        );
        assert!(signed.iter().any(|(name, value)| {
            name == "authorization"
                && value.contains("SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token")
        }));
    }

    #[test]
    fn auth_precedence_modes_and_default_chain() {
        let config = |api_key: &str| ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: api_key.to_string(),
            model: "m".to_string(),
        };
        {
            let _env = aws_env(&[]);
            let auth = resolve_request_auth(&config("k"), None).unwrap();
            assert!(matches!(auth, RequestAuth::Bearer(token) if token == "k"));
            let error =
                resolve_request_auth(&config("k"), Some(&json!({"auth": "sigv4"}))).unwrap_err();
            assert!(
                error.to_string().contains("does not accept apiKey"),
                "{error}"
            );
            let error =
                resolve_request_auth(&config(""), Some(&json!({"auth": "bearer"}))).unwrap_err();
            assert!(
                error.to_string().contains("bearer auth requires apiKey"),
                "{error}"
            );
            let error = resolve_request_auth(
                &config(""),
                Some(&json!({"profile": "opencode-test-missing-profile"})),
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("AWS default credential chain failed"),
                "{error}"
            );
        }
        {
            let _env = aws_env(&[
                ("AWS_ACCESS_KEY_ID", Some("AKIACHAINEXAMPLE")),
                ("AWS_SECRET_ACCESS_KEY", Some("chain-secret")),
                ("AWS_SESSION_TOKEN", Some("chain-session-token")),
                ("AWS_REGION", Some("us-west-2")),
            ]);
            let RequestAuth::SigV4 {
                credentials,
                region,
            } = resolve_request_auth(&config(""), None).unwrap()
            else {
                panic!("expected sigv4 chain");
            };
            assert_eq!(region, "us-west-2");
            assert_eq!(credentials.access_key_id, "AKIACHAINEXAMPLE");
            assert_eq!(
                credentials.session_token.as_deref(),
                Some("chain-session-token")
            );
            unsafe { std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAROTATEDEXAMPLE") };
            let RequestAuth::SigV4 { credentials, .. } =
                resolve_request_auth(&config(""), None).unwrap()
            else {
                panic!("expected rotated sigv4 chain");
            };
            assert_eq!(credentials.access_key_id, "AKIAROTATEDEXAMPLE");
        }
        {
            let _env = aws_env(&[
                ("AWS_BEARER_TOKEN_BEDROCK", Some("env-bearer-token")),
                ("AWS_ACCESS_KEY_ID", Some("AKIACHAINEXAMPLE")),
                ("AWS_SECRET_ACCESS_KEY", Some("chain-secret")),
            ]);
            let auth = resolve_request_auth(&config(""), None).unwrap();
            assert!(matches!(auth, RequestAuth::Bearer(token) if token == "env-bearer-token"));
        }
        {
            let _env = aws_env(&[
                ("AWS_BEARER_TOKEN_BEDROCK", Some("env-bearer-token")),
                ("AWS_REGION", Some("ap-southeast-2")),
                ("AWS_ACCESS_KEY_ID", Some("AKIACHAINEXAMPLE")),
                ("AWS_SECRET_ACCESS_KEY", Some("chain-secret")),
            ]);
            let RequestAuth::SigV4 {
                credentials,
                region,
            } = resolve_request_auth(&config(""), Some(&json!({"auth": "sigv4"}))).unwrap()
            else {
                panic!("expected sigv4");
            };
            assert_eq!(region, "ap-southeast-2");
            assert_eq!(credentials.access_key_id, "AKIACHAINEXAMPLE");
        }
    }

    #[test]
    fn sigv4_reads_shared_credentials_file() {
        let dir = std::env::temp_dir().join(format!(
            "stark-bedrock-auth-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials");
        std::fs::write(
            &path,
            "[default]\naws_access_key_id = DEFAULTKEY\naws_secret_access_key = default-secret\n\n[work]\naws_access_key_id = WORKKEY\naws_secret_access_key = work-secret\naws_session_token = work-token\n",
        )
        .unwrap();
        let credentials = shared_credentials_from_file(&path, "work").unwrap();
        assert_eq!(credentials.access_key_id, "WORKKEY");
        assert_eq!(credentials.secret_access_key, "work-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("work-token"));
        assert!(shared_credentials_from_file(&path, "missing").is_none());

        let config = ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: String::new(),
            model: "m".to_string(),
        };
        let _env = aws_env(&[
            ("AWS_SHARED_CREDENTIALS_FILE", Some(path.to_str().unwrap())),
            ("AWS_PROFILE", Some("work")),
            ("AWS_REGION", Some("eu-west-2")),
        ]);
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth(&config, None).unwrap()
        else {
            panic!("expected shared credentials sigv4");
        };
        assert_eq!(region, "eu-west-2");
        assert_eq!(credentials.access_key_id, "WORKKEY");
        drop(_env);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn endpoint_resolves_region_env_and_placeholders() {
        let config = |base_url: &str| ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: base_url.to_string(),
            api_key: "k".to_string(),
            model: "us.anthropic.claude-sonnet-4-6".to_string(),
        };
        let _env = aws_env(&[
            ("AWS_REGION", Some("eu-central-1")),
            ("AWS_DEFAULT_REGION", Some("us-gov-west-1")),
        ]);
        assert_eq!(
            endpoint_for(&config(""), None),
            "https://bedrock-runtime.eu-central-1.amazonaws.com/model/us.anthropic.claude-sonnet-4-6/converse-stream"
        );
        let placeholder = config("https://bedrock-runtime.${AWS_REGION}.amazonaws.com");
        assert_eq!(
            endpoint_for(&placeholder, None),
            "https://bedrock-runtime.eu-central-1.amazonaws.com/model/us.anthropic.claude-sonnet-4-6/converse-stream"
        );
        let native = json!({"region": "ap-southeast-2"});
        assert_eq!(
            endpoint_for(&placeholder, Some(&native)),
            "https://bedrock-runtime.ap-southeast-2.amazonaws.com/model/us.anthropic.claude-sonnet-4-6/converse-stream"
        );
        unsafe { std::env::remove_var("AWS_REGION") };
        assert_eq!(
            endpoint_for(&config(""), None),
            "https://bedrock-runtime.us-gov-west-1.amazonaws.com/model/us.anthropic.claude-sonnet-4-6/converse-stream"
        );
    }

    #[tokio::test]
    async fn sigv4_http_request_signs_and_sends_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        type CapturedAuth = (Vec<(String, String)>, Value);
        let captured: Arc<Mutex<CapturedAuth>> = Arc::new(Mutex::new((Vec::new(), Value::Null)));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let separator = [13u8, 10u8, 13, 10];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                let Some(position) = buffer
                    .windows(separator.len())
                    .position(|window| window == separator)
                else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                let mut lines = head.lines();
                let _request_line = lines.next().unwrap_or_default();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
                    })
                    .collect();
                let length = headers
                    .iter()
                    .find(|(name, _)| name == "content-length")
                    .and_then(|(_, value)| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() < position + separator.len() + length {
                    continue;
                }
                let body = &buffer[position + separator.len()..position + separator.len() + length];
                *seen.lock().unwrap() =
                    (headers, serde_json::from_slice(body).unwrap_or(Value::Null));
                break;
            }
            let frames = concat_frames([
                event_frame("messageStart", &json!({"role": "assistant"})),
                event_frame(
                    "contentBlockDelta",
                    &json!({"contentBlockIndex": 0, "delta": {"text": "Hi"}}),
                ),
                event_frame("contentBlockStop", &json!({"contentBlockIndex": 0})),
                event_frame("messageStop", &json!({"stopReason": "end_turn"})),
            ]);
            let mut response = Vec::new();
            response.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
            response.extend_from_slice(b"Content-Type: application/vnd.amazon.eventstream\r\n");
            response
                .extend_from_slice(format!("Content-Length: {}\r\n\r\n", frames.len()).as_bytes());
            response.extend_from_slice(&frames);
            let _ = socket.write_all(&response).await;
        });

        let provider = Provider::new(ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: format!("http://{address}"),
            api_key: String::new(),
            model: "us.anthropic.claude-sonnet-4-6".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::BedrockConverse);
        let native = json!({
            "auth": "sigv4",
            "region": "eu-west-1",
            "credentials": {
                "region": "us-east-1",
                "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
            }
        });
        let mut stream = provider
            .stream_chat_for_session(
                &[ChatMessage::user("hello")],
                &[],
                0.0,
                ProviderSession {
                    session_id: "session",
                    affinity: "affinity",
                    reasoning_effort: None,
                    max_tokens: None,
                    text_verbosity: None,
                    native: Some(&native),
                    cache_ttl: None,
                },
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let (headers, body) = captured.lock().unwrap().clone();
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let authorization = header("authorization").expect("authorization");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/"),
            "{authorization}"
        );
        assert!(
            authorization.contains("/eu-west-1/bedrock/aws4_request"),
            "{authorization}"
        );
        assert!(header("x-amz-date").is_some());
        assert!(header("x-amz-content-sha256").is_some());
        assert_eq!(header("x-amz-security-token"), None);
        assert_eq!(body["modelId"], json!("us.anthropic.claude-sonnet-4-6"));
        assert!(
            body.get("additionalModelRequestFields").is_none(),
            "auth settings must not leak into model fields: {body}"
        );
    }

    fn build_with_cache(
        config: &ProviderConfig,
        messages: &[ChatMessage],
        tools: &[Value],
        cache: CacheSetting,
    ) -> Result<Value, ProviderError> {
        build_body(&RequestBody {
            config,
            messages,
            tools,
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
            cache,
        })
    }

    #[test]
    fn cache_point_omitted_for_unsupported_models() {
        for id in [
            "deepseek.r1-v1:0",
            "meta.llama3-3-70b-instruct-v1:0",
            "mistral.mistral-large-2402-v1:0",
            "qwen.qwen3-coder-480b-a35b-v1:0",
            "openai.gpt-oss-120b-1:0",
            "cohere.command-r-v1:0",
            "anthropic.claude-instant-v1",
            "anthropic.claude-v1",
            "anthropic.claude-v2",
            "anthropic.claude-v2:1",
            "anthropic.claude-3-haiku-20240307-v1:0",
            "anthropic.claude-3-sonnet-20240229-v1:0",
            "anthropic.claude-3-opus-20240229-v1:0",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            "amazon.nova-lite-v1:0",
            "global.amazon.nova-2-lite-v1:0",
            "custom-model",
            "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc123",
        ] {
            for cache in [
                CacheSetting::Auto,
                CacheSetting::None,
                CacheSetting::Object {
                    tools: Some(true),
                    system: Some(true),
                    messages: Some(crate::cache::MessagesCacheSetting::Tail(3)),
                    ttl: None,
                },
            ] {
                let config = test_config(id);
                let messages = vec![
                    ChatMessage::system("System prefix"),
                    ChatMessage::user("Question"),
                    ChatMessage::system("Update"),
                    ChatMessage::assistant_tool_calls(
                        Some("Answer".to_string()),
                        vec![ToolCall::function("call_1", "lookup", "{}")],
                    ),
                    ChatMessage::tool("call_1", "Result"),
                ];
                let body = build_with_cache(&config, &messages, &[read_tool()], cache).unwrap();
                assert!(!body.to_string().contains("cachePoint"), "{id}: {body}");
                assert_eq!(body["modelId"], json!(id));
                assert_eq!(body["system"], json!([{"text": "System prefix"}]));
                assert_eq!(
                    body["toolConfig"]["tools"][0]["toolSpec"]["name"],
                    json!("read")
                );
            }
        }
    }

    #[test]
    fn claude_cache_point_support_ttl_and_placement() {
        for (id, supports_1h) in [
            ("anthropic.claude-3-5-sonnet-20241022-v2:0", false),
            ("us.anthropic.claude-3-5-haiku-20241022-v1:0", false),
            ("eu.anthropic.claude-3-7-sonnet-20250219-v1:0", false),
            ("apac.anthropic.claude-sonnet-4-20250514-v1:0", false),
            ("anthropic.claude-opus-4-20250514-v1:0", false),
            ("anthropic.claude-opus-4-1-20250805-v1:0", false),
            ("anthropic.claude-sonnet-4-5-20250929-v1:0", true),
            ("global.anthropic.claude-sonnet-99", true),
            (
                "arn:aws:bedrock:us-east-1::foundation-model/anthropic.claude-sonnet-4-6",
                true,
            ),
            (
                "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-6",
                true,
            ),
        ] {
            for ttl_request in [None, Some("1h")] {
                let config = test_config(id);
                let cache = match ttl_request {
                    Some(ttl) => CacheSetting::from_ttl(Some(ttl)),
                    None => CacheSetting::Auto,
                };
                let body = build_with_cache(
                    &config,
                    &[ChatMessage::system("Agent"), ChatMessage::user("Question")],
                    &[read_tool()],
                    cache,
                )
                .unwrap();
                let marker = if ttl_request.is_some() && supports_1h {
                    json!({"cachePoint": {"type": "default", "ttl": "1h"}})
                } else {
                    json!({"cachePoint": {"type": "default"}})
                };
                let tools = body["toolConfig"]["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 2, "{id}: {body}");
                assert_eq!(tools[0]["toolSpec"]["name"], json!("read"));
                assert_eq!(tools[1], marker, "{id}: {body}");
                assert_eq!(
                    body["system"],
                    json!([{"text": "Agent"}, marker]),
                    "{id}: {body}"
                );
                assert_eq!(
                    body["messages"],
                    json!([{
                        "role": "user",
                        "content": [{"text": "Question"}, marker],
                    }]),
                    "{id}: {body}"
                );
                if ttl_request.is_none() || !supports_1h {
                    assert!(!body.to_string().contains("\"ttl\""), "{id}: {body}");
                }
            }
        }
    }

    #[test]
    fn cache_policy_object_targets_and_tail() {
        let config = test_config("anthropic.claude-3-5-sonnet-20241022-v2:0");
        let messages = vec![
            ChatMessage::system("Base agent"),
            ChatMessage::user("first user"),
            ChatMessage::assistant("reply"),
            ChatMessage::user("latest user"),
        ];
        let tools = vec![read_tool()];
        let auto = build_with_cache(&config, &messages, &tools, CacheSetting::Auto).unwrap();
        assert_eq!(
            auto["toolConfig"]["tools"][1],
            json!({"cachePoint": {"type": "default"}})
        );
        assert_eq!(
            auto["system"],
            json!([
                {"text": "Base agent"},
                {"cachePoint": {"type": "default"}},
            ])
        );
        assert_eq!(
            auto["messages"],
            json!([
                {"role": "user", "content": [{"text": "first user"}]},
                {"role": "assistant", "content": [{"text": "reply"}]},
                {
                    "role": "user",
                    "content": [
                        {"text": "latest user"},
                        {"cachePoint": {"type": "default"}},
                    ],
                },
            ])
        );

        let none = build_with_cache(&config, &messages, &tools, CacheSetting::None).unwrap();
        assert!(!none.to_string().contains("cachePoint"), "{none}");

        let no_tools = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: Some(false),
                system: None,
                messages: None,
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(no_tools["toolConfig"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            no_tools["system"][1],
            json!({"cachePoint": {"type": "default"}})
        );
        assert_eq!(
            no_tools["messages"][2]["content"][1],
            json!({"cachePoint": {"type": "default"}})
        );

        let no_system = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: None,
                system: Some(false),
                messages: None,
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(no_system["system"], json!([{"text": "Base agent"}]));
        assert_eq!(
            no_system["toolConfig"]["tools"][1],
            json!({"cachePoint": {"type": "default"}})
        );

        let no_messages = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: None,
                system: None,
                messages: Some(crate::cache::MessagesCacheSetting::Disabled),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            no_messages["messages"],
            json!([
                {"role": "user", "content": [{"text": "first user"}]},
                {"role": "assistant", "content": [{"text": "reply"}]},
                {"role": "user", "content": [{"text": "latest user"}]},
            ])
        );

        let latest_assistant = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::LatestAssistant),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            latest_assistant["messages"][1],
            json!({
                "role": "assistant",
                "content": [
                    {"text": "reply"},
                    {"cachePoint": {"type": "default"}},
                ],
            })
        );

        let tail_two = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::Tail(2)),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            tail_two["messages"][1]["content"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            tail_two["messages"][2]["content"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn cache_point_after_media_and_tool_call() {
        let config = test_config("anthropic.claude-3-5-sonnet-20241022-v2:0");
        let media_only = build_with_cache(
            &config,
            &[ChatMessage::user_with_images(
                "",
                vec![ImagePart {
                    url: b64_url("image/png", "AAECAw=="),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            )],
            &[],
            CacheSetting::Auto,
        )
        .unwrap();
        assert_eq!(
            media_only["messages"][0]["content"],
            json!([
                {"image": {"format": "png", "source": {"bytes": "AAECAw=="}}},
                {"cachePoint": {"type": "default"}},
            ])
        );

        let tool_turn = vec![
            ChatMessage::user("Question"),
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "lookup", "{}")],
            ),
            ChatMessage::tool("call_1", "Result"),
        ];
        let assistant_mark = build_with_cache(
            &config,
            &tool_turn,
            &[read_tool()],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::LatestAssistant),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            assistant_mark["messages"][1],
            json!({
                "role": "assistant",
                "content": [
                    {"toolUse": {"toolUseId": "call_1", "name": "lookup", "input": {}}},
                    {"cachePoint": {"type": "default"}},
                ],
            })
        );
        assert!(
            !assistant_mark["messages"][2]
                .to_string()
                .contains("cachePoint"),
            "{}",
            assistant_mark["messages"][2]
        );
    }

    #[test]
    fn cache_point_on_tool_result_and_system_update_tail() {
        let config = test_config("anthropic.claude-3-5-sonnet-20241022-v2:0");
        let tool_turn = vec![
            ChatMessage::user("Question"),
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "lookup", "{}")],
            ),
            ChatMessage::tool("call_1", "Result"),
        ];
        let body = build_with_cache(&config, &tool_turn, &[], CacheSetting::Auto).unwrap();
        assert_eq!(
            body["messages"][2]["content"][1],
            json!({"cachePoint": {"type": "default"}})
        );
        assert!(
            !body["messages"][1].to_string().contains("cachePoint"),
            "{}",
            body["messages"][1]
        );

        let update = build_with_cache(
            &config,
            &[ChatMessage::user("Before."), ChatMessage::system("Update.")],
            &[],
            CacheSetting::Auto,
        )
        .unwrap();
        assert_eq!(
            update["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"text": "Before."},
                    {"text": "<system-update>\nUpdate.\n</system-update>"},
                    {"cachePoint": {"type": "default"}},
                ],
            }])
        );
    }

    #[test]
    fn lowers_generation_options_and_tool_choice_from_native() {
        let config = test_config("us.anthropic.claude-sonnet-4-6");
        let tools = vec![read_tool()];
        let native = json!({
            "topP": 0.8,
            "topK": 40,
            "stop": ["STOP", "END"],
            "toolChoice": {"type": "required"},
        });
        let body = build(
            &config,
            &[ChatMessage::user("hi")],
            &tools,
            None,
            Some(64),
            Some(&native),
        )
        .unwrap();
        assert_eq!(
            body["inferenceConfig"],
            json!({"maxTokens": 64, "temperature": 0, "topP": 0.8, "stopSequences": ["STOP", "END"]})
        );
        assert_eq!(body["additionalModelRequestFields"], json!({"top_k": 40}));
        assert_eq!(body["toolConfig"]["toolChoice"], json!({"any": {}}));

        for (choice, expected) in [
            (json!({"type": "auto"}), Some(json!({"auto": {}}))),
            (json!({"type": "none"}), None),
            (
                json!({"type": "tool", "name": "read"}),
                Some(json!({"tool": {"name": "read"}})),
            ),
        ] {
            let body = build(
                &config,
                &[ChatMessage::user("hi")],
                &tools,
                None,
                None,
                Some(&json!({"toolChoice": choice})),
            )
            .unwrap();
            match expected {
                Some(expected) => assert_eq!(body["toolConfig"]["toolChoice"], expected),
                None => assert!(body["toolConfig"].get("toolChoice").is_none()),
            }
        }

        for malformed in [
            json!({"topP": "fast"}),
            json!({"topK": "many"}),
            json!({"stop": "END"}),
            json!({"stop": [1]}),
            json!({"toolChoice": {"type": "sometimes"}}),
            json!({"toolChoice": {"type": "tool"}}),
        ] {
            assert!(
                build(
                    &config,
                    &[ChatMessage::user("hi")],
                    &tools,
                    None,
                    None,
                    Some(&malformed),
                )
                .is_err(),
                "malformed options must fail: {malformed}"
            );
        }
    }

    #[test]
    fn lowers_s3_audio_video_and_declared_mime_overrides() {
        let config = test_config("us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        let messages = vec![ChatMessage::user_with_images(
            "",
            vec![
                ImagePart {
                    url: "s3://example-bucket/interview.wav".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/x-wav".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "s3://example-bucket/clip.mov".to_string(),
                    note: String::new(),
                    mime_type: Some("video/quicktime".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/mpeg".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "data:image/png;base64,BBBB".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
            ],
        )];
        let body = build(&config, &messages, &[], None, None, None).unwrap();
        assert_eq!(
            body["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"audio": {"format": "wav", "source": {"s3Location": {"uri": "s3://example-bucket/interview.wav"}}}},
                    {"video": {"format": "mov", "source": {"s3Location": {"uri": "s3://example-bucket/clip.mov"}}}},
                    {"audio": {"format": "mp3", "source": {"bytes": "AAAA"}}},
                    {"video": {"format": "mp4", "source": {"bytes": "BBBB"}}},
                ],
            }])
        );

        let s3_image = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "s3://example-bucket/image.png".to_string(),
                note: String::new(),
                mime_type: Some("image/png".to_string()),
                native: None,
            }],
        )];
        let error = build(&config, &s3_image, &[], None, None, None).unwrap_err();
        assert!(
            error.to_string().contains("requires inline media"),
            "{error}"
        );
    }

    async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> (String, Vec<(String, String)>, String) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let separator = b"\r\n\r\n";
        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            assert!(read > 0, "unexpected EOF while reading request");
            buffer.extend_from_slice(&chunk[..read]);
            let Some(position) = buffer
                .windows(separator.len())
                .position(|window| window == separator)
            else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
            let mut lines = head.lines();
            let method_and_path = lines.next().unwrap_or_default().to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
                })
                .collect();
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = position + separator.len();
            if buffer.len() < body_start + length {
                while buffer.len() < body_start + length {
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "unexpected EOF while reading body");
                    buffer.extend_from_slice(&chunk[..read]);
                }
            }
            return (
                method_and_path,
                headers,
                String::from_utf8_lossy(&buffer[body_start..body_start + length]).to_string(),
            );
        }
    }

    async fn write_http_response(
        socket: &mut tokio::net::TcpStream,
        status: &str,
        content_type: &str,
        body: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
    }

    fn empty_config() -> ProviderConfig {
        ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: String::new(),
            model: "m".to_string(),
        }
    }

    #[tokio::test]
    async fn async_chain_resolves_web_identity_and_container_credentials() {
        let dir = std::env::temp_dir().join(format!(
            "stark-bedrock-web-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join("token");
        std::fs::write(&token_path, "web-identity-token").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        type Captured = (String, Vec<(String, String)>, String);
        let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            write_http_response(
                &mut socket,
                "200 OK",
                "text/xml",
                "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>ASIAWEB</AccessKeyId><SecretAccessKey>web-secret</SecretAccessKey><SessionToken>web-session</SessionToken></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>",
            )
            .await;
        });
        let _env = aws_env(&[
            (
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                Some(token_path.to_str().unwrap()),
            ),
            ("AWS_ROLE_ARN", Some("arn:aws:iam::123456789012:role/web")),
            ("AWS_ROLE_SESSION_NAME", Some("session-web")),
            ("AWS_ENDPOINT_URL_STS", Some(&format!("http://{address}"))),
            ("AWS_REGION", Some("us-east-1")),
        ]);
        let client = reqwest::Client::new();
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth_async(&client, &empty_config(), None)
            .await
            .unwrap()
        else {
            panic!("expected sigv4");
        };
        assert_eq!(region, "us-east-1");
        assert_eq!(credentials.access_key_id, "ASIAWEB");
        assert_eq!(credentials.secret_access_key, "web-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("web-session"));
        {
            let requests = captured.lock().unwrap();
            let (request_line, headers, body) = &requests[0];
            assert!(
                request_line.starts_with("POST / HTTP/1.1"),
                "{request_line}"
            );
            assert!(headers.iter().all(|(name, _)| name != "authorization"));
            assert!(body.contains("Action=AssumeRoleWithWebIdentity"), "{body}");
            assert!(body.contains("RoleSessionName=session-web"), "{body}");
            assert!(
                body.contains("WebIdentityToken=web-identity-token"),
                "{body}"
            );
        }
        drop(_env);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            write_http_response(
                &mut socket,
                "200 OK",
                "application/json",
                r#"{"AccessKeyId":"ASIAECS","SecretAccessKey":"ecs-secret","Token":"ecs-token"}"#,
            )
            .await;
        });
        let _env = aws_env(&[
            (
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                Some(&format!("http://{address}/creds")),
            ),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN", Some("container-token")),
            ("AWS_REGION", Some("us-west-2")),
        ]);
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth_async(&client, &empty_config(), None)
            .await
            .unwrap()
        else {
            panic!("expected sigv4");
        };
        assert_eq!(region, "us-west-2");
        assert_eq!(credentials.access_key_id, "ASIAECS");
        assert_eq!(credentials.secret_access_key, "ecs-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("ecs-token"));
        let requests = captured.lock().unwrap();
        assert!(requests[0].0.starts_with("GET /creds HTTP/1.1"));
        assert!(
            requests[0]
                .1
                .iter()
                .any(|(name, value)| { name == "authorization" && value == "container-token" })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn async_chain_resolves_imds_and_sso_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        type Captured = (String, Vec<(String, String)>, String);
        let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            for index in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                seen.lock().unwrap().push(request);
                match index {
                    0 => {
                        write_http_response(&mut socket, "200 OK", "text/plain", "imds-token").await
                    }
                    1 => {
                        write_http_response(&mut socket, "200 OK", "text/plain", "role-name\n")
                            .await
                    }
                    _ => {
                        write_http_response(
                            &mut socket,
                            "200 OK",
                            "application/json",
                            r#"{"Code":"Success","AccessKeyId":"ASIAIMDS","SecretAccessKey":"imds-secret","Token":"imds-session"}"#,
                        )
                        .await;
                    }
                }
            }
        });
        let _env = aws_env(&[
            (
                "AWS_EC2_METADATA_SERVICE_ENDPOINT",
                Some(&format!("http://{address}")),
            ),
            ("AWS_REGION", Some("us-east-2")),
        ]);
        let client = reqwest::Client::new();
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth_async(&client, &empty_config(), None)
            .await
            .unwrap()
        else {
            panic!("expected sigv4");
        };
        assert_eq!(region, "us-east-2");
        assert_eq!(credentials.access_key_id, "ASIAIMDS");
        assert_eq!(credentials.secret_access_key, "imds-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("imds-session"));
        {
            let requests = captured.lock().unwrap();
            assert!(requests[0].0.starts_with("PUT /latest/api/token HTTP/1.1"));
            assert!(requests[1].1.iter().any(|(name, value)| {
                name == "x-aws-ec2-metadata-token" && value == "imds-token"
            }));
            assert!(requests[2].0.contains("/security-credentials/role-name"));
            assert!(requests[2].1.iter().any(|(name, value)| {
                name == "x-aws-ec2-metadata-token" && value == "imds-token"
            }));
        }
        drop(_env);

        let dir = std::env::temp_dir().join(format!(
            "stark-bedrock-sso-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config");
        let credentials_path = dir.join("credentials");
        let cache_dir = dir.join("sso-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(&credentials_path, "").unwrap();
        let start_url = "https://example.awsapps.com/start";
        std::fs::write(
            &config_path,
            format!(
                "[profile sso]\nsso_start_url = {start_url}\nsso_region = us-east-1\nsso_account_id = 123456789012\nsso_role_name = Developer\n"
            ),
        )
        .unwrap();
        std::fs::write(
            cache_dir.join(format!("{}.json", sha1_hex(start_url))),
            r#"{"accessToken":"sso-token","expiresAt":"2099-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            write_http_response(
                &mut socket,
                "200 OK",
                "application/json",
                r#"{"roleCredentials":{"accessKeyId":"ASIASSO","secretAccessKey":"sso-secret","sessionToken":"sso-session"}}"#,
            )
            .await;
        });
        let _env = aws_env(&[
            ("AWS_PROFILE", Some("sso")),
            ("AWS_CONFIG_FILE", Some(config_path.to_str().unwrap())),
            (
                "AWS_SHARED_CREDENTIALS_FILE",
                Some(credentials_path.to_str().unwrap()),
            ),
            ("AWS_SSO_CACHE_DIR", Some(cache_dir.to_str().unwrap())),
            ("AWS_ENDPOINT_URL_SSO", Some(&format!("http://{address}"))),
            ("AWS_REGION", Some("us-east-1")),
        ]);
        let RequestAuth::SigV4 {
            credentials,
            region,
        } = resolve_request_auth_async(&client, &empty_config(), None)
            .await
            .unwrap()
        else {
            panic!("expected sigv4");
        };
        assert_eq!(region, "us-east-1");
        assert_eq!(credentials.access_key_id, "ASIASSO");
        assert_eq!(credentials.secret_access_key, "sso-secret");
        assert_eq!(credentials.session_token.as_deref(), Some("sso-session"));
        let requests = captured.lock().unwrap();
        assert!(
            requests[0].0.starts_with("GET /federation/credentials?"),
            "{}",
            requests[0].0
        );
        assert!(requests[0].0.contains("account_id=123456789012"));
        assert!(requests[0].0.contains("role_name=Developer"));
        assert!(
            requests[0]
                .1
                .iter()
                .any(|(name, value)| { name == "x-amz-sso_bearer_token" && value == "sso-token" })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
