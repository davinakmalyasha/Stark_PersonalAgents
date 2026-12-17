//! Environment secrets — a port of upstream
//! `packages/core/src/env-secret.ts` + `env-secret/redact.ts`
//! (MIT, OpenCode authors).
//!
//! Write-only secret values scoped global/project, injected into shell
//! command environments when the `env_secrets` flag is on, and scrubbed
//! from tool output on a best-effort basis. Values rotated or removed
//! during this process's lifetime stay in the retired set so retained
//! shell output keeps scrubbing (upstream `rememberRetired`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;
use sqlx::Row as _;

use crate::{ChatStore, StoreError};

/// Upstream `RESERVED_NAMES`: names a secret may never shadow.
pub const RESERVED_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "IFS",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "NODE_OPTIONS",
    "BUN_OPTIONS",
    "OPENCODE_SESSION_ID",
    "OPENCODE_PASSWORD",
    "OPENCODE_FLAGS",
    "OPENCODE_CONFIG",
];

pub const MIN_SECRET_LENGTH: usize = 6;

#[derive(Clone, Debug)]
pub struct EnvSecretRecord {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub project_id: Option<String>,
    pub value: String,
    pub time_created: i64,
    pub time_updated: i64,
}

impl EnvSecretRecord {
    /// Upstream `EnvSecret.Summary` — never includes the value.
    pub fn summary_json(&self) -> Value {
        let mut out = serde_json::json!({
            "id": self.id,
            "name": self.name,
            "scope": self.scope,
            "timeCreated": self.time_created,
            "timeUpdated": self.time_updated,
        });
        if let Some(project_id) = &self.project_id {
            out["projectID"] = serde_json::json!(project_id);
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct InvalidEnvSecret {
    pub message: String,
    pub field: Option<String>,
}

impl std::fmt::Display for InvalidEnvSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[derive(Debug)]
pub enum EnvSecretError {
    Invalid(InvalidEnvSecret),
    Store(StoreError),
}

impl std::fmt::Display for EnvSecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvSecretError::Invalid(error) => write!(f, "{error}"),
            EnvSecretError::Store(error) => write!(f, "{error}"),
        }
    }
}

impl From<StoreError> for EnvSecretError {
    fn from(error: StoreError) -> Self {
        EnvSecretError::Store(error)
    }
}

impl From<sqlx::Error> for EnvSecretError {
    fn from(error: sqlx::Error) -> Self {
        EnvSecretError::Store(StoreError::Sqlx(error))
    }
}

fn invalid(field: &str, message: impl Into<String>) -> EnvSecretError {
    EnvSecretError::Invalid(InvalidEnvSecret {
        message: message.into(),
        field: Some(field.to_string()),
    })
}

/// Upstream `EnvSecret.Name`: `^[A-Z_][A-Z0-9_]*$`, 1–128 chars.
pub fn validate_name(name: &str) -> Result<(), EnvSecretError> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "name",
            "name must be a POSIX-style uppercase environment variable name",
        ))
    }
}

fn validate_value(value: &str) -> Result<(), EnvSecretError> {
    if value.is_empty() || value.len() > 65536 || value.contains('\0') {
        return Err(invalid("value", "Secret value is invalid"));
    }
    Ok(())
}

fn validate_scope(scope: &str, project_id: Option<&str>) -> Result<(), EnvSecretError> {
    match scope {
        "project" if project_id.is_none() => Err(invalid(
            "projectID",
            "projectID is required for project-scoped secrets",
        )),
        "global" if project_id.is_some() => Err(invalid(
            "projectID",
            "projectID must be omitted for global secrets",
        )),
        "global" | "project" => Ok(()),
        _ => Err(invalid("scope", "scope must be global or project")),
    }
}

fn scope_key(scope: &str, project_id: Option<&str>) -> String {
    if scope == "global" {
        "global".to_string()
    } else {
        format!("project:{}", project_id.unwrap_or_default())
    }
}

fn new_secret_id() -> String {
    let now = chrono::Utc::now().timestamp_millis();
    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
    format!("sec_{now:x}{rand:06x}")
}

// ---------------------------------------------------------------------------
// Retired values + redactor cache (upstream `rememberRetired`/`redactors`).

type RetiredMap = BTreeMap<String, Vec<(String, String)>>;

fn retired_map() -> &'static Mutex<RetiredMap> {
    static RETIRED: OnceLock<Mutex<RetiredMap>> = OnceLock::new();
    RETIRED.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn remember_retired(key: &str, name: &str, value: &str) {
    let mut map = retired_map().lock().unwrap_or_else(|p| p.into_inner());
    let entries = map.entry(key.to_string()).or_default();
    if !entries.iter().any(|(n, v)| n == name && v == value) {
        entries.push((name.to_string(), value.to_string()));
    }
}

fn retired_for(key: &str) -> Vec<(String, String)> {
    retired_map()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(key)
        .cloned()
        .unwrap_or_default()
}

type RedactorCache = HashMap<(std::path::PathBuf, String), Arc<Redactor>>;

fn redactor_cache() -> &'static Mutex<RedactorCache> {
    static CACHE: OnceLock<Mutex<RedactorCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Upstream `invalidate`: a global write clears every cached redactor;
/// a project write clears only that project's.
pub fn invalidate_redactors(scope: &str, project_id: Option<&str>) {
    let mut cache = redactor_cache().lock().unwrap_or_else(|p| p.into_inner());
    if scope == "global" {
        cache.clear();
    } else if let Some(project) = project_id {
        cache.retain(|(_, cached), _| cached != project);
    }
}

/// Process-cached `ChatStore` per harness root for hot paths (shell
/// injection, tool-output scrubbing): opening a fresh pool per tool
/// call would dominate Code Mode scripts. The cache holds a pool, so
/// reads still see other connections' committed writes; the redactor
/// cache above is invalidated explicitly on set/remove.
pub async fn cached_store(harness_root: &Path) -> Result<ChatStore, StoreError> {
    static STORES: OnceLock<Mutex<HashMap<std::path::PathBuf, ChatStore>>> = OnceLock::new();
    let stores = STORES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(store) = stores
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(harness_root)
        .cloned()
    {
        return Ok(store);
    }
    let store = ChatStore::open(harness_root).await?;
    stores
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(harness_root.to_path_buf(), store.clone());
    Ok(store)
}

fn secret_record(row: &sqlx::sqlite::SqliteRow) -> EnvSecretRecord {
    EnvSecretRecord {
        id: row.try_get("id").unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        scope: row.try_get("scope").unwrap_or_default(),
        project_id: row.try_get("project_id").unwrap_or(None),
        value: row.try_get("value").unwrap_or_default(),
        time_created: row.try_get("time_created").unwrap_or(0),
        time_updated: row.try_get("time_updated").unwrap_or(0),
    }
}

const COLUMNS: &str = "id, name, scope, project_id, value, time_created, time_updated";

impl ChatStore {
    async fn env_secrets_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS env_secrets (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                scope TEXT NOT NULL,
                scope_key TEXT NOT NULL,
                project_id TEXT,
                value TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                UNIQUE(scope_key, name)
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn env_secret_row(
        &self,
        scope_key: &str,
        name: &str,
    ) -> Result<Option<EnvSecretRecord>, StoreError> {
        self.env_secrets_ensure().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM env_secrets WHERE scope_key = ? AND name = ?"
        )))
        .bind(scope_key)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| secret_record(&row)))
    }

    /// Upstream `list` ordering/filters (`listCondition`).
    pub async fn env_secret_list(
        &self,
        project_id: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Vec<EnvSecretRecord>, StoreError> {
        self.env_secrets_ensure().await?;
        let (condition, binds): (&str, Vec<Option<String>>) = match (scope, project_id) {
            (Some("global"), _) => ("WHERE scope = 'global'", vec![]),
            (Some("project"), Some(project)) => (
                "WHERE scope = 'project' AND project_id = ?",
                vec![Some(project.to_string())],
            ),
            (Some("project"), None) => ("WHERE scope = 'project'", vec![]),
            (None, Some(project)) => (
                "WHERE (scope = 'global' AND project_id IS NULL) \
                 OR (scope = 'project' AND project_id = ?)",
                vec![Some(project.to_string())],
            ),
            _ => ("", vec![]),
        };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM env_secrets {condition} \
             ORDER BY name ASC, scope ASC, time_created ASC"
        )));
        for bind in &binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(&self.pool).await?;
        Ok(rows.iter().map(secret_record).collect())
    }

    /// Creates or rotates a secret (upstream `set` upsert semantics).
    pub async fn env_secret_set(
        &self,
        name: &str,
        value: &str,
        scope: &str,
        project_id: Option<&str>,
    ) -> Result<EnvSecretRecord, EnvSecretError> {
        self.env_secret_set_with_project_check(name, value, scope, project_id, None)
            .await
    }

    /// `env_secret_set` with an optional project-existence check run in
    /// upstream validation order (after name/value, before writes).
    pub async fn env_secret_set_with_project_check(
        &self,
        name: &str,
        value: &str,
        scope: &str,
        project_id: Option<&str>,
        project_exists: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
    ) -> Result<EnvSecretRecord, EnvSecretError> {
        validate_scope(scope, project_id)?;
        validate_name(name)?;
        if RESERVED_NAMES.contains(&name) {
            return Err(invalid(
                "name",
                format!("Environment variable name is reserved: {name}"),
            ));
        }
        validate_value(value)?;
        if scope == "project"
            && let (Some(project_id), Some(project_exists)) = (project_id, project_exists)
            && !project_exists(project_id)
        {
            return Err(invalid(
                "projectID",
                format!("Unknown project: {project_id}"),
            ));
        }
        self.env_secrets_ensure().await?;
        let key = scope_key(scope, project_id);
        if let Some(previous) = self.env_secret_row(&key, name).await?
            && previous.value != value
        {
            remember_retired(&key, name, &previous.value);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let id = new_secret_id();
        sqlx::query(
            "INSERT INTO env_secrets \
             (id, name, scope, scope_key, project_id, value, time_created, time_updated) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(scope_key, name) DO UPDATE SET \
             value = excluded.value, time_updated = excluded.time_updated",
        )
        .bind(&id)
        .bind(name)
        .bind(scope)
        .bind(&key)
        .bind(project_id)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        let row = self.env_secret_row(&key, name).await?.ok_or_else(|| {
            EnvSecretError::Store(StoreError::Invalid("secret was not stored".into()))
        })?;
        invalidate_redactors(scope, project_id);
        Ok(row)
    }

    /// Removes a secret if present (upstream `remove`); returns the
    /// deleted row so callers can retire its value.
    pub async fn env_secret_remove(
        &self,
        name: &str,
        scope: &str,
        project_id: Option<&str>,
    ) -> Result<Option<EnvSecretRecord>, EnvSecretError> {
        validate_scope(scope, project_id)?;
        validate_name(name)?;
        self.env_secrets_ensure().await?;
        let key = scope_key(scope, project_id);
        let Some(previous) = self.env_secret_row(&key, name).await? else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM env_secrets WHERE scope_key = ? AND name = ?")
            .bind(&key)
            .bind(name)
            .execute(&self.pool)
            .await?;
        remember_retired(&key, name, &previous.value);
        invalidate_redactors(scope, project_id);
        Ok(Some(previous))
    }

    /// Internal runtime resolver (upstream `resolve`): project-scoped
    /// secrets override global secrets of the same name.
    pub async fn env_secret_resolve(
        &self,
        project_id: &str,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        self.env_secrets_ensure().await?;
        let rows = sqlx::query(
            "SELECT name, scope, value FROM env_secrets \
                 WHERE (scope = 'global' AND project_id IS NULL) \
                 OR (scope = 'project' AND project_id = ?) \
                 ORDER BY name ASC, scope ASC, time_created ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = BTreeMap::new();
        // Globals first, then project rows override (two passes over
        // the name/scope-sorted rows).
        for wanted in ["global", "project"] {
            for row in &rows {
                if row.try_get::<String, _>("scope").unwrap_or_default() == wanted {
                    let name: String = row.try_get("name").unwrap_or_default();
                    let value: String = row.try_get("value").unwrap_or_default();
                    out.insert(name, value);
                }
            }
        }
        Ok(out)
    }

    /// Cached-per-project redactor over active + retired values.
    pub async fn env_secret_redactor(
        &self,
        harness_root: &Path,
        project_id: &str,
    ) -> Result<Arc<Redactor>, StoreError> {
        let cache_key = (harness_root.to_path_buf(), project_id.to_string());
        if let Some(cached) = redactor_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key)
            .cloned()
        {
            return Ok(cached);
        }
        let active = self.env_secret_resolve(project_id).await?;
        let mut retired = retired_for("global");
        retired.extend(retired_for(&scope_key("project", Some(project_id))));
        let built = Arc::new(Redactor::create(&active, &retired));
        redactor_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(cache_key, built.clone());
        Ok(built)
    }
}

// ---------------------------------------------------------------------------
// Redactor (upstream env-secret/redact.ts).

pub struct Redactor {
    /// (needle, replacement) sorted longest-needle-first.
    needles: Vec<(String, String)>,
}

impl Redactor {
    pub fn create(secrets: &BTreeMap<String, String>, retired: &[(String, String)]) -> Self {
        let mut needles: HashMap<String, String> = HashMap::new();
        let mut register = |name: &str, raw: &str| {
            let replacement = format!("[REDACTED:{name}]");
            for candidate in variants(raw) {
                if candidate.len() >= MIN_SECRET_LENGTH {
                    needles
                        .entry(candidate)
                        .or_insert_with(|| replacement.clone());
                }
            }
        };
        for (name, raw) in secrets {
            register(name, raw);
        }
        for (name, value) in retired {
            register(name, value);
        }
        let mut ordered: Vec<(String, String)> = needles.into_iter().collect();
        ordered.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
        Self { needles: ordered }
    }

    pub fn active(&self) -> bool {
        !self.needles.is_empty()
    }

    pub fn text(&self, input: &str) -> String {
        if self.needles.is_empty() || input.len() < MIN_SECRET_LENGTH {
            return input.to_string();
        }
        let mut out = String::with_capacity(input.len());
        let mut pos = 0;
        while pos < input.len() {
            let rest = &input[pos..];
            let mut matched: Option<&(String, String)> = None;
            for needle in &self.needles {
                if rest.starts_with(needle.0.as_str()) {
                    matched = Some(needle);
                    break;
                }
            }
            if let Some((needle, replacement)) = matched {
                out.push_str(replacement);
                pos += needle.len();
            } else {
                let ch = rest.chars().next().unwrap();
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
        out
    }

    /// Recursive JSON-value scrub (upstream `value` walk).
    pub fn value(&self, input: &Value) -> Value {
        match input {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => Value::Array(items.iter().map(|v| self.value(v)).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (self.text(k), self.value(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

fn variants(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |candidate: String| {
        if candidate.len() >= MIN_SECRET_LENGTH && !out.contains(&candidate) {
            out.push(candidate);
        }
    };
    add(raw.to_string());
    let trimmed = raw.trim();
    if trimmed != raw {
        add(trimmed.to_string());
    }
    add(base64_encode(raw.as_bytes(), false));
    add(base64_encode(raw.as_bytes(), true));
    add(base64_encode(format!("{raw}\n").as_bytes(), false));
    let escaped = serde_json::to_string(raw).unwrap_or_default();
    let escaped = escaped
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&escaped)
        .to_string();
    if escaped != raw {
        add(escaped);
    }
    let encoded = encode_uri_component(raw);
    if encoded != raw {
        add(encoded.clone());
        add(lowercase_hex_escapes(&encoded));
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8], url_safe: bool) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        let idx = |shift: u32| ((triple >> shift) & 63) as usize;
        let c = |i: usize| -> char {
            let ch = B64[i] as char;
            if url_safe {
                match ch {
                    '+' => '-',
                    '/' => '_',
                    other => other,
                }
            } else {
                ch
            }
        };
        out.push(c(idx(18)));
        out.push(c(idx(12)));
        if chunk.len() > 1 {
            out.push(c(idx(6)));
        }
        if chunk.len() > 2 {
            out.push(c(idx(0)));
        }
    }
    if !url_safe {
        while !out.len().is_multiple_of(4) {
            out.push('=');
        }
    }
    out
}

/// JS `encodeURIComponent` (unescaped: A-Z a-z 0-9 - _ . ! ~ * ' ( )).
fn encode_uri_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for byte in raw.bytes() {
        let ch = byte as char;
        let safe = ch.is_ascii_alphanumeric()
            || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')');
        if safe {
            out.push(ch);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 15) as usize] as char);
        }
    }
    out
}

fn lowercase_hex_escapes(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = String::with_capacity(encoded.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'%'
            && pos + 2 < bytes.len()
            && bytes[pos + 1].is_ascii_hexdigit()
            && bytes[pos + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push((bytes[pos + 1] as char).to_ascii_lowercase());
            out.push((bytes[pos + 2] as char).to_ascii_lowercase());
            pos += 3;
        } else {
            out.push(bytes[pos] as char);
            pos += 1;
        }
    }
    out
}

/// Names of every secret currently effective for a project (for the
/// instruction source): global first, project overrides, name-sorted.
pub async fn effective_secret_names(
    store: &ChatStore,
    project_id: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let rows = store.env_secret_list(Some(project_id), None).await?;
    let mut effective: BTreeMap<String, String> = BTreeMap::new();
    for wanted in ["global", "project"] {
        for row in rows.iter().filter(|row| row.scope == wanted) {
            effective.insert(row.name.clone(), wanted.to_string());
        }
    }
    Ok(effective.into_iter().collect())
}

/// Secret names currently effective (deduped set) — used by callers
/// that only need presence checks.
pub fn secret_name_set(rows: &[EnvSecretRecord]) -> HashSet<String> {
    rows.iter().map(|row| row.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_store(dir: &Path) -> ChatStore {
        ChatStore::open(dir).await.unwrap()
    }

    #[test]
    fn name_and_value_validation_matches_upstream() {
        assert!(validate_name("ELEVENLABS_API_KEY").is_ok());
        assert!(validate_name("_OK1").is_ok());
        assert!(validate_name("lower").is_err());
        assert!(validate_name("1ABC").is_err());
        assert!(validate_name("").is_err());
        assert!(validate_name(&"A".repeat(129)).is_err());
        assert!(validate_value("x").is_ok());
        assert!(validate_value("").is_err());
        assert!(validate_value("a\0b").is_err());
    }

    #[tokio::test]
    async fn set_resolve_project_overrides_global() {
        let dir = tempfile::tempdir().unwrap();
        let store = test_store(dir.path()).await;
        let global = store
            .env_secret_set("API_KEY", "global-value", "global", None)
            .await
            .unwrap();
        assert_eq!(global.scope, "global");
        assert!(global.project_id.is_none());
        assert!(global.summary_json().get("projectID").is_none());
        assert!(
            global.summary_json()["id"]
                .as_str()
                .unwrap()
                .starts_with("sec_")
        );

        assert!(
            store
                .env_secret_set("PATH", "x", "global", None)
                .await
                .unwrap_err()
                .to_string()
                .contains("reserved")
        );
        assert!(
            store
                .env_secret_set("P_KEY", "x", "project", None)
                .await
                .unwrap_err()
                .to_string()
                .contains("projectID is required")
        );
        assert!(
            store
                .env_secret_set("G_KEY", "x", "global", Some("ws-1"))
                .await
                .unwrap_err()
                .to_string()
                .contains("must be omitted")
        );

        store
            .env_secret_set("API_KEY", "project-value", "project", Some("ws-1"))
            .await
            .unwrap();
        let resolved = store.env_secret_resolve("ws-1").await.unwrap();
        assert_eq!(resolved["API_KEY"], "project-value");
        let other = store.env_secret_resolve("ws-2").await.unwrap();
        assert_eq!(other["API_KEY"], "global-value");

        // Rotation keeps id + created time, bumps updated.
        let rotated = store
            .env_secret_set("API_KEY", "global-rotated", "global", None)
            .await
            .unwrap();
        assert_eq!(rotated.id, global.id);
        assert_eq!(rotated.time_created, global.time_created);

        // List filters.
        assert_eq!(
            store
                .env_secret_list(Some("ws-1"), None)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            store
                .env_secret_list(None, Some("global"))
                .await
                .unwrap()
                .len(),
            1
        );

        // Remove retires the value for redaction.
        let removed = store
            .env_secret_remove("API_KEY", "global", None)
            .await
            .unwrap()
            .expect("removed");
        assert_eq!(removed.value, "global-rotated");
        assert!(
            store
                .env_secret_remove("API_KEY", "global", None)
                .await
                .unwrap()
                .is_none()
        );
        let redactor = store.env_secret_redactor(dir.path(), "ws-9").await.unwrap();
        assert_eq!(
            redactor.text("leak global-rotated leak"),
            "leak [REDACTED:API_KEY] leak"
        );
    }

    #[test]
    fn redactor_variants_and_longest_first() {
        let mut active = BTreeMap::new();
        active.insert("SHORT".to_string(), "abc".to_string());
        active.insert("KEY".to_string(), "super-secret-value".to_string());
        let redactor = Redactor::create(&active, &[]);
        assert!(redactor.active());
        assert_eq!(
            redactor.text("the super-secret-value is out"),
            "the [REDACTED:KEY] is out"
        );
        // Below-minimum secrets are never needled.
        assert_eq!(redactor.text("abc stays"), "abc stays");
        // Base64 variant.
        let b64 = base64_encode(b"super-secret-value", false);
        assert_eq!(
            redactor.text(&format!("encoded {b64}")),
            "encoded [REDACTED:KEY]"
        );
        // JSON value walk.
        let scrubbed = redactor.value(&serde_json::json!({"k": "super-secret-value"}));
        assert_eq!(scrubbed["k"], "[REDACTED:KEY]");
        assert!(!Redactor::create(&BTreeMap::new(), &[]).active());
    }
}
