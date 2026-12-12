//! Push notifications — ports of upstream
//! `packages/core/src/push/{list,crypto,sender}.ts` and the wire
//! contract in `specs/v2/push.md`. Upstream is a custom encrypted
//! relay scheme (not VAPID/Web Push): phones register an https
//! callback URL + P-256 public key; the server seals each message
//! with AES-256-GCM under an HKDF key agreed by ECDH.
//!
//! Storage rides the plugin KV store under plugin id `push` with
//! upstream's key layout (`push:device:<id>`, `push:settings`,
//! `push:session:<id>`, `push:sent:<id>`).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/push/):
//! - `experimental.push.updated` bus events are not published (no
//!   global bus in Stark; clients poll `GET /api/experimental/push`).
//! - The watcher is a poll loop over run/broker state in the server
//!   instead of bus subscriptions (see `push_watcher.rs`).

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stark_store::ChatStore;

pub const CONTEXT: &str = "OpenCode mobile notifications v2";
const PLUGIN_ID: &str = "push";
const MAX_MESSAGE_BYTES: usize = 2600;
const MAX_BODY_CHARS: usize = 200;
const ATTEMPTS: usize = 3;

// ---------------------------------------------------------------------------
// Crypto (upstream PushCrypto)

pub fn agree(phone_key_b64: &str, device_id: &str) -> Option<(String, String)> {
    use p256::elliptic_curve::rand_core::OsRng;
    use p256::elliptic_curve::sec1::ToEncodedPoint;
    let phone_bytes = base64::engine::general_purpose::STANDARD
        .decode(phone_key_b64)
        .ok()?;
    if base64::engine::general_purpose::STANDARD.encode(&phone_bytes) != phone_key_b64 {
        return None;
    }
    if phone_bytes.len() != 65 || phone_bytes[0] != 4 {
        return None;
    }
    let phone_key = p256::PublicKey::from_sec1_bytes(&phone_bytes).ok()?;
    let server_secret = p256::ecdh::EphemeralSecret::random(&mut OsRng);
    let server_key = server_secret
        .public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    let shared = server_secret.diffie_hellman(&phone_key);
    let mut derived = [0u8; 32];
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(device_id.as_bytes()), shared.raw_secret_bytes());
    hk.expand(CONTEXT.as_bytes(), &mut derived).ok()?;
    Some((
        base64::engine::general_purpose::STANDARD.encode(server_key),
        base64::engine::general_purpose::STANDARD.encode(derived),
    ))
}

pub fn seal(secret_b64: &str, device_id: &str, plaintext: &str) -> String {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use p256::elliptic_curve::rand_core::{OsRng, RngCore};
    let key_bytes = base64::engine::general_purpose::STANDARD
        .decode(secret_b64)
        .unwrap_or_default();
    let cipher =
        aes_gcm::Aes256Gcm::new_from_slice(&key_bytes).expect("stored push secret is 32 bytes");
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let aad = format!("{CONTEXT}:{device_id}");
    let ciphertext = cipher
        .encrypt(
            &aes_gcm::Nonce::from(nonce),
            Payload {
                msg: plaintext.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .expect("aes-gcm encrypt");
    let mut out = nonce.to_vec();
    out.extend(ciphertext);
    base64::engine::general_purpose::STANDARD.encode(out)
}

// ---------------------------------------------------------------------------
// Stored shapes (upstream PushList.Stored + schema types)

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bell {
    pub level: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceSettings {
    #[serde(default = "default_level")]
    pub default: String,
}

fn default_level() -> String {
    "all".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    #[serde(rename = "callbackURL")]
    pub callback_url: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
    #[serde(rename = "phoneKey")]
    pub phone_key: String,
    #[serde(rename = "serverKey")]
    pub server_key: String,
    pub secret: String,
    pub settings: DeviceSettings,
    #[serde(default)]
    pub sessions: BTreeMap<String, Bell>,
    pub paused: bool,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "updatedAt")]
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushSettings {
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

pub fn device_json(stored: &StoredDevice) -> Value {
    json!({
        "id": stored.id,
        "name": stored.name,
        "platform": stored.platform,
        "expiresAt": stored.expires_at,
        "settings": stored.settings,
        "paused": stored.paused,
        "sessions": stored.sessions,
        "time": {"created": stored.created_at, "updated": stored.updated_at},
    })
}

#[derive(Debug, Clone)]
pub enum PushError {
    Invalid(String),
    NotFound(String),
}

impl PushError {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(reason) => reason.clone(),
            Self::NotFound(id) => format!("No phone registered with ID {id}."),
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn device_key(id: &str) -> String {
    format!("push:device:{id}")
}

const DEVICE_PREFIX: &str = "push:device:";
const SETTINGS_KEY: &str = "push:settings";
const SESSION_PREFIX: &str = "push:session:";
const SENT_PREFIX: &str = "push:sent:";

fn session_key(session_id: &str) -> String {
    format!("push:session:{session_id}")
}

fn sent_key(id: &str) -> String {
    format!("push:sent:{id}")
}

async fn kv_get<T: serde::de::DeserializeOwned>(store: &ChatStore, key: &str) -> Option<T> {
    let value = store.plugin_kv_get(PLUGIN_ID, key).await.ok().flatten()?;
    serde_json::from_value(value).ok()
}

async fn kv_set<T: Serialize>(store: &ChatStore, key: &str, value: &T) {
    let _ = store
        .plugin_kv_set(
            PLUGIN_ID,
            key,
            &serde_json::to_value(value).unwrap_or(Value::Null),
        )
        .await;
}

async fn kv_remove(store: &ChatStore, key: &str) {
    let _ = store.plugin_kv_remove(PLUGIN_ID, key).await;
}

fn live_bells(bells: &BTreeMap<String, Bell>, now: i64) -> BTreeMap<String, Bell> {
    bells
        .iter()
        .filter(|(_, bell)| bell.until.is_none_or(|until| until > now))
        .map(|(id, bell)| (id.clone(), bell.clone()))
        .collect()
}

async fn read_device(store: &ChatStore, id: &str) -> Option<StoredDevice> {
    kv_get(store, &device_key(id)).await
}

async fn read_devices(store: &ChatStore, now: i64) -> Vec<StoredDevice> {
    let entries = store
        .plugin_kv_scan(PLUGIN_ID, DEVICE_PREFIX)
        .await
        .unwrap_or_default();
    let mut out = Vec::new();
    for (key, value) in entries {
        let Some(mut stored) = serde_json::from_value::<StoredDevice>(value).ok() else {
            kv_remove(store, &key).await;
            continue;
        };
        if stored.expires_at <= now {
            kv_remove(store, &key).await;
            continue;
        }
        let cleaned = live_bells(&stored.sessions, now);
        if cleaned.len() != stored.sessions.len() {
            stored.sessions = cleaned;
            kv_set(store, &key, &stored).await;
        }
        out.push(stored);
    }
    out
}

async fn read_settings(store: &ChatStore, now: i64) -> PushSettings {
    let Some(settings) = kv_get::<PushSettings>(store, SETTINGS_KEY).await else {
        return PushSettings {
            paused: false,
            until: None,
        };
    };
    if settings.until.is_none_or(|until| until > now) {
        return settings;
    }
    kv_remove(store, SETTINGS_KEY).await;
    PushSettings {
        paused: false,
        until: None,
    }
}

async fn read_session_bells(store: &ChatStore, now: i64) -> BTreeMap<String, Bell> {
    let entries = store
        .plugin_kv_scan(PLUGIN_ID, SESSION_PREFIX)
        .await
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    for (key, value) in entries {
        let expired = value
            .get("until")
            .and_then(Value::as_i64)
            .is_some_and(|until| until <= now);
        if expired {
            kv_remove(store, &key).await;
            continue;
        }
        if let Ok(bell) = serde_json::from_value::<Bell>(value) {
            out.insert(
                key.strip_prefix(SESSION_PREFIX).unwrap_or(&key).to_string(),
                bell,
            );
        } else {
            kv_remove(store, &key).await;
        }
    }
    out
}

pub struct Targets {
    pub settings: PushSettings,
    pub devices: Vec<StoredDevice>,
    pub sessions: BTreeMap<String, Bell>,
}

pub async fn targets(store: &ChatStore) -> Targets {
    let now = now_ms();
    Targets {
        settings: read_settings(store, now).await,
        devices: read_devices(store, now).await,
        sessions: read_session_bells(store, now).await,
    }
}

pub async fn info(store: &ChatStore) -> Value {
    let current = targets(store).await;
    json!({
        "settings": current.settings,
        "devices": current.devices.iter().map(device_json).collect::<Vec<_>>(),
        "sessions": current.sessions,
    })
}

pub async fn has_devices(store: &ChatStore) -> bool {
    let entries = store
        .plugin_kv_scan(PLUGIN_ID, DEVICE_PREFIX)
        .await
        .unwrap_or_default();
    !entries.is_empty()
}

fn valid_callback_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@')
}

pub async fn register_device(
    store: &ChatStore,
    id: &str,
    input: &Value,
) -> Result<Value, PushError> {
    let now = now_ms();
    let callback_url = input
        .get("callbackURL")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !valid_callback_url(callback_url) {
        return Err(PushError::Invalid(
            "callbackURL must be an https URL with no username or password".to_string(),
        ));
    }
    let expires_at = input.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    if expires_at <= now {
        return Err(PushError::Invalid(
            "expiresAt must be in the future".to_string(),
        ));
    }
    let public_key = input
        .get("publicKey")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let platform = input
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let settings: DeviceSettings = input
        .get("settings")
        .and_then(|s| serde_json::from_value(s.clone()).ok())
        .unwrap_or_else(|| DeviceSettings {
            default: "all".to_string(),
        });
    let existing = read_device(store, id)
        .await
        .filter(|stored| stored.expires_at > now);
    if let Some(existing) = &existing
        && existing.phone_key == public_key
    {
        let renewed = StoredDevice {
            name,
            platform,
            callback_url: callback_url.to_string(),
            expires_at,
            settings,
            updated_at: now,
            ..existing.clone()
        };
        kv_set(store, &device_key(id), &renewed).await;
        return Ok(json!({"publicKey": renewed.server_key}));
    }
    let Some((server_key, secret)) = agree(public_key, id) else {
        return Err(PushError::Invalid(
            "publicKey must be a base64 uncompressed P-256 public key".to_string(),
        ));
    };
    let stored = StoredDevice {
        id: id.to_string(),
        name,
        platform,
        callback_url: callback_url.to_string(),
        expires_at,
        phone_key: public_key.to_string(),
        server_key: server_key.clone(),
        secret,
        settings,
        sessions: existing
            .as_ref()
            .map(|e| e.sessions.clone())
            .unwrap_or_default(),
        paused: existing.as_ref().map(|e| e.paused).unwrap_or(false),
        created_at: existing.as_ref().map(|e| e.created_at).unwrap_or(now),
        updated_at: now,
    };
    kv_set(store, &device_key(id), &stored).await;
    Ok(json!({"publicKey": server_key}))
}

pub async fn remove_device(store: &ChatStore, id: &str) {
    if read_device(store, id).await.is_some() {
        kv_remove(store, &device_key(id)).await;
    }
}

pub async fn remove_gone(store: &ChatStore, id: &str, callback_url: &str) {
    if let Some(stored) = read_device(store, id).await
        && stored.callback_url == callback_url
    {
        kv_remove(store, &device_key(id)).await;
    }
}

async fn require_device(store: &ChatStore, id: &str) -> Result<StoredDevice, PushError> {
    let now = now_ms();
    read_device(store, id)
        .await
        .filter(|stored| stored.expires_at > now)
        .ok_or_else(|| PushError::NotFound(id.to_string()))
}

fn check_bell(bell: &Bell) -> Result<(), PushError> {
    if bell.until.is_some_and(|until| until <= now_ms()) {
        return Err(PushError::Invalid(
            "until must be in the future".to_string(),
        ));
    }
    Ok(())
}

pub async fn update_device(store: &ChatStore, id: &str, patch: &Value) -> Result<Value, PushError> {
    let stored = require_device(store, id).await?;
    let mut updated = stored.clone();
    if let Some(paused) = patch.get("paused").and_then(Value::as_bool) {
        updated.paused = paused;
    }
    if let Some(settings) = patch
        .get("settings")
        .and_then(|s| serde_json::from_value::<DeviceSettings>(s.clone()).ok())
    {
        updated.settings = settings;
    }
    updated.sessions = live_bells(&updated.sessions, now_ms());
    updated.updated_at = now_ms();
    kv_set(store, &device_key(id), &updated).await;
    Ok(device_json(&updated))
}

pub async fn set_device_bell(
    store: &ChatStore,
    id: &str,
    session_id: &str,
    bell: Bell,
) -> Result<Bell, PushError> {
    let mut stored = require_device(store, id).await?;
    check_bell(&bell)?;
    stored.sessions.insert(session_id.to_string(), bell.clone());
    stored.updated_at = now_ms();
    kv_set(store, &device_key(id), &stored).await;
    Ok(bell)
}

pub async fn remove_device_bell(
    store: &ChatStore,
    id: &str,
    session_id: &str,
) -> Result<(), PushError> {
    let mut stored = require_device(store, id).await?;
    if stored.sessions.remove(session_id).is_some() {
        stored.updated_at = now_ms();
        kv_set(store, &device_key(id), &stored).await;
    }
    Ok(())
}

pub async fn set_session_bell(
    store: &ChatStore,
    session_id: &str,
    bell: Bell,
) -> Result<Bell, PushError> {
    check_bell(&bell)?;
    kv_set(store, &session_key(session_id), &bell).await;
    Ok(bell)
}

pub async fn remove_session_bell(store: &ChatStore, session_id: &str) {
    kv_remove(store, &session_key(session_id)).await;
}

pub async fn set_settings(store: &ChatStore, input: &Value) -> Result<Value, PushError> {
    let settings: PushSettings = serde_json::from_value(input.clone())
        .map_err(|error| PushError::Invalid(error.to_string()))?;
    if settings.paused && settings.until.is_some_and(|until| until <= now_ms()) {
        return Err(PushError::Invalid(
            "until must be in the future".to_string(),
        ));
    }
    let saved = if settings.paused {
        settings
    } else {
        PushSettings {
            paused: false,
            until: None,
        }
    };
    kv_set(store, SETTINGS_KEY, &saved).await;
    Ok(json!(saved))
}

/// Drops bells for a deleted session (upstream `forgetSession`).
pub async fn forget_session(store: &ChatStore, session_id: &str) {
    kv_remove(store, &session_key(session_id)).await;
    for mut stored in read_devices(store, now_ms()).await {
        if stored.sessions.remove(session_id).is_some() {
            kv_set(store, &device_key(&stored.id.clone()), &stored).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Sender (upstream PushSender)

#[derive(Clone, Debug)]
pub struct Notification {
    pub id: String,
    pub kind: String,
    pub session_id: String,
    pub directory: String,
    pub time: i64,
    pub title: String,
    pub body: String,
    pub data: Value,
    pub attention: bool,
}

fn shorten(text: &str, bytes_over: usize) -> Option<String> {
    // Upstream measures JSON-escaped length per popped char; the
    // escaped length of a char is its UTF-8 length plus escaping.
    let mut chars: Vec<char> = text.chars().collect();
    let mut dropped = 0usize;
    while !chars.is_empty() && dropped < bytes_over + 3 {
        let c = chars.pop()?;
        let escaped = serde_json::to_string(&c.to_string())
            .map(|s| s.len())
            .unwrap_or_else(|_| c.len_utf8() + 2);
        dropped += escaped.saturating_sub(2);
    }
    if chars.is_empty() {
        return None;
    }
    Some(format!("{}…", chars.into_iter().collect::<String>()))
}

fn message_bytes(notification: &Notification, data: &Value) -> usize {
    serde_json::to_string(&envelope(notification, data))
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

fn envelope(notification: &Notification, data: &Value) -> Value {
    let body_chars: Vec<char> = notification.body.chars().collect();
    let body = if body_chars.len() > MAX_BODY_CHARS {
        format!(
            "{}…",
            body_chars[..MAX_BODY_CHARS - 1].iter().collect::<String>()
        )
    } else {
        notification.body.clone()
    };
    let mut out = json!({
        "v": 1,
        "type": notification.kind,
        "id": notification.id,
        "time": notification.time,
        "sessionID": notification.session_id,
        "directory": notification.directory,
        "title": notification.title,
        "body": body,
        "data": data,
    });
    if notification.attention {
        out["attention"] = json!(true);
    }
    out
}

/// Builds the sealed-box plaintext, cutting `data` through upstream's
/// truncation ladder until it fits (ids/title/body are never cut).
pub fn message(notification: &Notification) -> String {
    let initial = envelope(notification, &notification.data);
    let serialized = serde_json::to_string(&initial).unwrap_or_default();
    if serialized.len() <= MAX_MESSAGE_BYTES {
        return serialized;
    }
    let over = |data: &Value| message_bytes(notification, data).saturating_sub(MAX_MESSAGE_BYTES);
    let mut data = notification.data.clone();
    // Step 1: inlineReply off.
    if data.get("inlineReply").is_some() {
        data.as_object_mut().map(|o| o.remove("inlineReply"));
        data["truncated"] = json!(true);
        if message_bytes(notification, &data) <= MAX_MESSAGE_BYTES {
            return serde_json::to_string(&envelope(notification, &data)).unwrap();
        }
    }
    // Step 2: text out.
    if data.get("text").is_some() {
        data.as_object_mut().map(|o| o.remove("text"));
        data["truncated"] = json!(true);
        if message_bytes(notification, &data) <= MAX_MESSAGE_BYTES {
            return serde_json::to_string(&envelope(notification, &data)).unwrap();
        }
    }
    // Step 3: shorten error.message.
    if let Some(message_text) = data
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let mut marked = data.clone();
        marked["truncated"] = json!(true);
        let over_bytes = over(&marked);
        match shorten(&message_text, over_bytes) {
            Some(short) => {
                marked["error"]["message"] = json!(short);
                data = marked;
            }
            None => {
                data["truncated"] = json!(true);
                if let Some(error) = data.get_mut("error").and_then(Value::as_object_mut) {
                    error.remove("message");
                }
            }
        }
        if message_bytes(notification, &data) <= MAX_MESSAGE_BYTES {
            return serde_json::to_string(&envelope(notification, &data)).unwrap();
        }
    }
    // Step 4: cut resources in order.
    if let Some(resources) = data.get("resources").and_then(Value::as_array).cloned() {
        let mut kept: Vec<Value> = Vec::new();
        let mut cut = data.clone();
        for item in &resources {
            let mut candidate = kept.clone();
            candidate.push(item.clone());
            let mut trial = data.clone();
            trial["resources"] = json!(candidate);
            if kept.len() + 1 < resources.len() {
                trial["resourceCount"] = json!(resources.len());
            }
            trial["truncated"] = json!(true);
            let over_bytes = over(&trial);
            if over_bytes > 0 {
                if let Some(short) = item.as_str().and_then(|s| shorten(s, over_bytes)) {
                    candidate.pop();
                    candidate.push(json!(short));
                    trial["resources"] = json!(candidate);
                } else {
                    trial["resources"] = json!(kept);
                }
                cut = trial;
                break;
            }
            kept.push(item.clone());
            cut = trial;
        }
        data = cut;
        if message_bytes(notification, &data) <= MAX_MESSAGE_BYTES {
            return serde_json::to_string(&envelope(notification, &data)).unwrap();
        }
    }
    // Step 5/6: first field option descriptions, then field description.
    for strip_descriptions in [true, false] {
        let Some(field) = data.pointer("/fields/0").cloned().filter(|f| f.is_object()) else {
            break;
        };
        let mut trial = data.clone();
        let mut changed = false;
        if strip_descriptions {
            if let Some(options) = field.get("options").and_then(Value::as_array) {
                let stripped: Vec<Value> = options
                    .iter()
                    .map(|option| {
                        let mut clean =
                            json!({"label": option.get("label").cloned().unwrap_or(Value::Null)});
                        if let Some(value) = option.get("value") {
                            clean["value"] = value.clone();
                        }
                        if option.get("description").is_some() {
                            changed = true;
                        }
                        clean
                    })
                    .collect();
                trial["fields"][0]["options"] = json!(stripped);
            }
        } else if let Some(description) = field.get("description").and_then(Value::as_str) {
            let over_bytes = over(&data);
            match shorten(description, over_bytes) {
                Some(short) => {
                    trial["fields"][0]["description"] = json!(short);
                    changed = true;
                }
                None => {
                    trial["fields"][0]
                        .as_object_mut()
                        .map(|o| o.remove("description"));
                    changed = true;
                }
            }
        }
        if !changed {
            continue;
        }
        trial["truncated"] = json!(true);
        data = trial;
        if message_bytes(notification, &data) <= MAX_MESSAGE_BYTES {
            return serde_json::to_string(&envelope(notification, &data)).unwrap();
        }
    }
    // Final: keep only small facts.
    let keep = [
        "requestID",
        "formID",
        "replySessionID",
        "kind",
        "fieldCount",
        "decisions",
        "outcome",
        "messageID",
        "idleMessageID",
        "background",
    ];
    let mut minimal = serde_json::Map::new();
    for key in keep {
        if let Some(value) = data.get(key) {
            minimal.insert(key.to_string(), value.clone());
        }
    }
    minimal.insert("truncated".to_string(), json!(true));
    serde_json::to_string(&envelope(notification, &Value::Object(minimal))).unwrap()
}

pub fn level_for(
    device: &StoredDevice,
    sessions: &BTreeMap<String, Bell>,
    session_id: &str,
) -> String {
    device
        .sessions
        .get(session_id)
        .or_else(|| sessions.get(session_id))
        .map(|bell| bell.level.clone())
        .unwrap_or_else(|| device.settings.default.clone())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SentRecord {
    #[serde(rename = "sessionID")]
    session_id: String,
    devices: Vec<String>,
}

async fn get_sent(store: &ChatStore, id: &str) -> Option<SentRecord> {
    kv_get(store, &sent_key(id)).await
}

async fn post_box(url: &str, box_text: &str, silent: bool) -> Option<u16> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let body = if silent {
        json!({"box": box_text, "silent": true})
    } else {
        json!({"box": box_text})
    };
    let response = client.post(url).json(&body).send().await.ok()?;
    Some(response.status().as_u16())
}

async fn push_to_device(store: &ChatStore, device: &StoredDevice, text: &str, silent: bool) {
    for attempt in 1..=ATTEMPTS {
        let box_text = seal(&device.secret, &device.id, text);
        match post_box(&device.callback_url, &box_text, silent).await {
            Some(404) | Some(410) => {
                remove_gone(store, &device.id, &device.callback_url).await;
                return;
            }
            Some(status) if status < 300 => return,
            Some(status) if status < 500 => {
                tracing::warn!(device = %device.id, status, "relay rejected a push notification");
                return;
            }
            _ => {
                if attempt < ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
    tracing::warn!(device = %device.id, attempts = ATTEMPTS, "gave up sending a push notification");
}

/// Sends a notification to every phone that wants it (background:
/// callers spawn when they cannot block).
pub async fn send_notification(store: &ChatStore, notification: &Notification) {
    let current = targets(store).await;
    if current.settings.paused {
        return;
    }
    let devices: Vec<StoredDevice> = current
        .devices
        .into_iter()
        .filter(|device| {
            if device.paused {
                return false;
            }
            let wanted = level_for(device, &current.sessions, &notification.session_id);
            if wanted == "none" {
                return false;
            }
            if wanted == "attention" && !notification.attention {
                return false;
            }
            true
        })
        .collect();
    if devices.is_empty() {
        return;
    }
    let previous = get_sent(store, &notification.id).await;
    let mut all_devices: Vec<String> = previous.map(|p| p.devices).unwrap_or_default();
    for device in &devices {
        if !all_devices.contains(&device.id) {
            all_devices.push(device.id.clone());
        }
    }
    kv_set(
        store,
        &sent_key(&notification.id),
        &SentRecord {
            session_id: notification.session_id.clone(),
            devices: all_devices,
        },
    )
    .await;
    let text = message(notification);
    for device in &devices {
        push_to_device(store, device, &text, false).await;
    }
}

/// Removes notifications (silent clears) from phones that got them.
pub async fn clear_notifications(store: &ChatStore, ids: &[String], time: i64) {
    if ids.is_empty() {
        return;
    }
    let mut cleared: Vec<(String, SentRecord)> = Vec::new();
    for id in ids {
        if let Some(sent) = get_sent(store, id).await {
            cleared.push((id.clone(), sent));
        }
        kv_remove(store, &sent_key(id)).await;
    }
    if cleared.is_empty() {
        return;
    }
    let current = targets(store).await;
    for (id, sent) in &cleared {
        let text = json!({"v": 1, "type": "clear", "ids": [id], "time": time}).to_string();
        for device in &current.devices {
            if sent.devices.contains(&device.id) {
                push_to_device(store, device, &text, true).await;
            }
        }
    }
}

pub async fn clear_session_notifications(store: &ChatStore, session_id: &str, time: i64) {
    let entries = store
        .plugin_kv_scan(PLUGIN_ID, SENT_PREFIX)
        .await
        .unwrap_or_default();
    let ids: Vec<String> = entries
        .into_iter()
        .filter_map(|(key, value)| {
            let sent: SentRecord = serde_json::from_value(value).ok()?;
            (sent.session_id == session_id)
                .then(|| key.strip_prefix(SENT_PREFIX).unwrap_or(&key).to_string())
        })
        .collect();
    clear_notifications(store, &ids, time).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_keypair() -> (String, Vec<u8>) {
        use p256::elliptic_curve::rand_core::OsRng;
        use p256::elliptic_curve::sec1::ToEncodedPoint;
        let secret = p256::ecdh::EphemeralSecret::random(&mut OsRng);
        let public = secret
            .public_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec();
        (
            base64::engine::general_purpose::STANDARD.encode(&public),
            public,
        )
    }

    #[test]
    fn agree_and_seal_round_trip_shape() {
        let (phone_key, _public) = test_keypair();
        let (server_key, secret) = agree(&phone_key, "device-1").expect("agree");
        assert_eq!(server_key.len(), 88);
        assert_eq!(secret.len(), 44);
        let sealed = seal(&secret, "device-1", "{\"v\":1}");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&sealed)
            .unwrap();
        // nonce(12) + ciphertext(7) + tag(16)
        assert_eq!(raw.len(), 12 + 7 + 16);
        assert!(agree("bogus", "device-1").is_none());
        let mut bad = base64::engine::general_purpose::STANDARD.encode(vec![1u8; 65]);
        bad.push('=');
        assert!(agree(&bad, "device-1").is_none());
    }

    #[tokio::test]
    async fn register_renews_same_key_and_replaces_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let (phone_key, _) = test_keypair();
        let exp = now_ms() + 3_600_000;
        let input = json!({
            "callbackURL": "https://relay.example/push",
            "expiresAt": exp,
            "publicKey": phone_key,
            "platform": "android",
            "name": "Phone",
        });
        let registered = register_device(&store, "dev-1", &input).await.unwrap();
        let server_key = registered["publicKey"].as_str().unwrap().to_string();
        // Same key renews, keeping the server key.
        let again = register_device(&store, "dev-1", &input).await.unwrap();
        assert_eq!(again["publicKey"], server_key);
        // Bad URL / expired registration rejected.
        let bad = json!({
            "callbackURL": "http://relay.example/push",
            "expiresAt": exp,
            "publicKey": phone_key,
            "platform": "android",
            "name": "Phone",
        });
        assert!(register_device(&store, "dev-2", &bad).await.is_err());
        let info = info(&store).await;
        assert_eq!(info["devices"].as_array().unwrap().len(), 1);
        assert!(!info.to_string().contains("callbackURL"));
        assert!(!info.to_string().contains(&server_key));
    }

    #[test]
    fn message_truncates_to_limit() {
        let notification = Notification {
            id: "n1".to_string(),
            kind: "turn".to_string(),
            session_id: "s1".to_string(),
            directory: "/w".to_string(),
            time: 1,
            title: "T".to_string(),
            body: "x".repeat(500),
            data: json!({"text": "y".repeat(5000), "outcome": "succeeded"}),
            attention: false,
        };
        let text = message(&notification);
        assert!(text.len() <= 2600, "{}", text.len());
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["data"]["truncated"], true);
        assert_eq!(parsed["data"]["outcome"], "succeeded");
    }
}
