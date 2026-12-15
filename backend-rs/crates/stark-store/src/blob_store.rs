//! Media/blob dedup store (upstream `media_blob` flag surface).
//!
//! Mirrors the upstream OpenCode blob store (`vendor/opencode`:
//! `packages/core/src/blob-store.ts`, `packages/core/src/session/blob.ts`,
//! `packages/protocol/src/groups/blob.ts` + `media.ts`): content-addressed
//! blobs named by the hex SHA-256 of their bytes, so identical bytes are
//! stored once no matter how many times (or by whom) they are put.
//!
//! Deliberate divergences from upstream, forced by collapsing its two
//! tables into Stark's single `chats.db`:
//! - Upstream keeps one `blob_v2` row per blob *ID* (its `hash` column is
//!   indexed, not unique) plus a `<data>/blobs/<hash>` file per distinct
//!   byte string, and session media link to rows through `blob_ref`;
//!   rows sharing a hash share the file. Stark has no per-blob ID, name,
//!   metadata, dimensions, or session label, so this module keeps one
//!   `media_blob` row per hash with the bytes inline — the shape of
//!   upstream's legacy `blob` table (`session/sql.ts`: `hash` PK, `mime`,
//!   `bytes`, `data`, `time_created`), which `SessionBlob` still reads as
//!   a fallback. A repeated put therefore dedups the row as well as the
//!   bytes: it returns the existing row with `deduplicated: true` and the
//!   first writer's mime/`created_at` win.
//! - `blob_ref` rows link blobs to session messages (recorded when
//!   user images externalize, rebuilt on fork/import by rollout scan,
//!   released on session delete/revert). The media content route
//!   serves only referenced blobs and blob delete refuses while
//!   referenced (upstream `SessionBlob.read` / `InUseError` parity at
//!   the handler layer); `delete_blob` itself stays unconditional.
//! - Listing uses `limit`/`offset` instead of upstream's opaque
//!   base64-JSON cursor (`ListCursor` in `packages/schema/src/
//!   blob-store.ts`, carrying its filter plus a time/id anchor and
//!   direction). The observable semantics are preserved: newest first,
//!   default limit 50, and a literal case-sensitive mime *prefix* filter
//!   via `substr(mime, 1, length(?)) = ?` (upstream avoids `LIKE`, which
//!   is case-insensitive for ASCII and treats `%`/`_` as wildcards).
//!   Ties on `created_at` break by `hash` ascending, the analogue of
//!   upstream's `desc(time_created), asc(id)`.
//! - A 64 MiB size cap ([`MAX_BLOB_BYTES`]). Upstream `write` streams
//!   unbounded input to disk and neither `blob-store.ts` nor the
//!   protocol imposes a limit; Stark holds the bytes in one SQLite
//!   `BLOB` and in memory, so the cap keeps a single call from
//!   exhausting either. This is a divergence to revisit if generated
//!   media larger than 64 MiB must be storeable.
//!
//! Hash/mime semantics, verified against upstream:
//! - Hash: lowercase hex SHA-256 (`createHash("sha256")...digest("hex")`,
//!   `blob-store.ts` `Bytes.of`/`store`); the branded pattern is
//!   `^[0-9a-f]{64}$` (`BlobStore.Hash`, and `MediaHash` in
//!   `groups/media.ts`). [`get_blob`]/[`blob_info`]/[`delete_blob`]
//!   reject anything else with [`StoreError::Invalid`] — the analogue of
//!   the media route's `InvalidRequestError` for a malformed hash,
//!   distinct from a well-formed hash that is simply absent (`None`).
//! - Mime: sniffed from the first 64 bytes and, when sniffing succeeds,
//!   the sniffed type *wins over* the caller's claimed type
//!   (`Media.detectMediaType(head) ?? options.mime ??
//!   "application/octet-stream"`, `blob-store.ts`); the claimed type is
//!   only a fallback and is stored verbatim (trimmed). Upstream sniffing
//!   (`packages/ai/src/utils/media-type.ts` `detectMediaType`, ported as
//!   [`detect_media_type`]) covers png/jpeg/gif/webp/pdf and assorted
//!   audio/video containers — it does *not* sniff text, so plain text
//!   falls back to the claimed type or `application/octet-stream`.
//! - `created_at` is integer epoch milliseconds (`Date.now()` upstream
//!   `time_created`), unlike the ISO-text timestamps elsewhere in Stark.

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use crate::StoreError;

/// Largest blob [`put_blob`] accepts. Upstream imposes no cap (see module
/// docs); 64 MiB matches the in-memory cache bound upstream
/// `SessionBlob` uses for decoded media (`CACHE_LIMIT`).
pub const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
/// Default list page size, matching upstream `LIST_LIMIT` / the protocol
/// `Blob.ListQuery` default.
pub const LIST_DEFAULT_LIMIT: usize = 50;
/// Upper bound on one list page; upstream accepts any positive limit.
pub const LIST_MAX_LIMIT: usize = 1000;

/// Metadata for one stored blob (no bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobInfo {
    /// Lowercase hex SHA-256 of the bytes; the primary key.
    pub hash: String,
    /// Sniffed media type, else the claimed type, else
    /// `application/octet-stream` (see module docs).
    pub mime: String,
    /// Length of the stored bytes.
    pub size: i64,
    /// Epoch milliseconds when the (first) row was stored.
    pub created_at: i64,
    /// Only meaningful on the value returned by [`put_blob`]: `true`
    /// when the bytes were already stored and nothing was written.
    /// Reads always report `false`.
    pub deduplicated: bool,
    /// Client-owned display name (upstream `Blob.Info.name`), set via
    /// update; `None` until named.
    pub name: Option<String>,
    /// Client-owned opaque metadata JSON (upstream `Blob.Info.metadata`).
    pub metadata: Option<Value>,
}

/// One stored blob with its bytes — the content-route payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobData {
    pub hash: String,
    pub mime: String,
    pub size: i64,
    pub created_at: i64,
    pub data: Vec<u8>,
    pub name: Option<String>,
    pub metadata: Option<Value>,
}

impl BlobData {
    pub fn info(&self) -> BlobInfo {
        BlobInfo {
            hash: self.hash.clone(),
            mime: self.mime.clone(),
            size: self.size,
            created_at: self.created_at,
            deduplicated: false,
            name: self.name.clone(),
            metadata: self.metadata.clone(),
        }
    }
}

/// Lowercase hex SHA-256 of `data` — the blob's identity. Callers that
/// only need to *name* media (e.g. measuring a message's attachments
/// without storing them) can use this without touching the database.
pub fn blob_hash(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// Creates `media_blob` and its list-ordering index if needed.
///
/// The index mirrors upstream's `blob_v2` indexes
/// (`blob-store/sql.ts`: `blob_v2_hash_idx`,
/// `blob_v2_session_hash_idx`, partial `blob_v2_session_idx` on
/// `(session_id, time_created)`) collapsed to this schema: the hash
/// index is subsumed by the primary key, there is no session label, so
/// `(created_at, hash)` is what remains — it serves the newest-first
/// list ordering with the hash tie-break.
pub(crate) async fn ensure_schema(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS media_blob (
            hash TEXT PRIMARY KEY,
            mime TEXT NOT NULL,
            size INTEGER NOT NULL,
            data BLOB NOT NULL,
            created_at INTEGER NOT NULL,
            name TEXT,
            metadata TEXT
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_media_blob_created ON media_blob(created_at, hash)",
    )
    .execute(pool)
    .await?;
    // Session media references (upstream `blob_ref`): which session
    // messages name each blob, for release-on-delete/revert and for
    // gating the media content route to referenced blobs only.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS blob_ref (
            session_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            blob_hash TEXT NOT NULL,
            seq INTEGER,
            PRIMARY KEY (session_id, message_id, blob_hash)
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_blob_ref_hash ON blob_ref(blob_hash)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_blob_ref_session_seq ON blob_ref(session_id, seq)")
        .execute(pool)
        .await?;
    // Name/metadata columns for pre-existing tables (duplicate-column
    // errors are the already-migrated signal).
    let _ = sqlx::query("ALTER TABLE media_blob ADD COLUMN name TEXT")
        .execute(pool)
        .await;
    let _ = sqlx::query("ALTER TABLE media_blob ADD COLUMN metadata TEXT")
        .execute(pool)
        .await;
    Ok(())
}

fn validate_hash(hash: &str) -> Result<(), StoreError> {
    if hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(());
    }
    Err(StoreError::Invalid(format!(
        "invalid blob hash (expected 64 lowercase hex chars): {hash}"
    )))
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Stores `data` under its SHA-256 hash, or returns the existing row
/// (`deduplicated: true`) when those bytes are already stored. The mime
/// is resolved as sniffed-from-bytes ?? `mime` ?? octet-stream (see
/// module docs). Rejects payloads over [`MAX_BLOB_BYTES`].
pub(crate) async fn put_blob(
    pool: &SqlitePool,
    data: &[u8],
    mime: Option<&str>,
) -> Result<BlobInfo, StoreError> {
    if data.len() > MAX_BLOB_BYTES {
        return Err(StoreError::Invalid(format!(
            "blob size {} exceeds the {MAX_BLOB_BYTES} byte limit",
            data.len()
        )));
    }
    let hash = blob_hash(data);
    // Upstream sniffs only the first 64 bytes of the stored stream.
    let head = &data[..data.len().min(64)];
    let resolved_mime = detect_media_type(head)
        .map(str::to_string)
        .or_else(|| {
            mime.map(str::trim)
                .filter(|claimed| !claimed.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let size = i64::try_from(data.len()).unwrap_or(i64::MAX);

    ensure_schema(pool).await?;
    // BEGIN IMMEDIATE so the existence check and the insert cannot race
    // another writer storing the same bytes (see `begin_immediate`).
    let mut tx = crate::begin_immediate(pool).await?;
    let existing = sqlx::query(
        "SELECT hash, mime, size, created_at, name, metadata FROM media_blob WHERE hash = ?",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(row) = existing {
        let mut info = info_from_row(&row);
        info.deduplicated = true;
        tx.commit().await?;
        return Ok(info);
    }
    let created_at = now_millis();
    sqlx::query(
        "INSERT INTO media_blob (hash, mime, size, data, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&hash)
    .bind(&resolved_mime)
    .bind(size)
    .bind(data)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(BlobInfo {
        hash,
        mime: resolved_mime,
        size,
        created_at,
        deduplicated: false,
        name: None,
        metadata: None,
    })
}

/// The stored bytes for `hash`, or `None` when no such blob exists.
pub(crate) async fn get_blob(
    pool: &SqlitePool,
    hash: &str,
) -> Result<Option<BlobData>, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let row = sqlx::query(
        "SELECT hash, mime, size, created_at, data, name, metadata FROM media_blob WHERE hash = ?",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| BlobData {
        hash: row.try_get::<String, _>("hash").unwrap_or_default(),
        mime: row.try_get::<String, _>("mime").unwrap_or_default(),
        size: row.try_get::<i64, _>("size").unwrap_or(0),
        created_at: row.try_get::<i64, _>("created_at").unwrap_or(0),
        data: row.try_get::<Vec<u8>, _>("data").unwrap_or_default(),
        name: row.try_get::<Option<String>, _>("name").ok().flatten(),
        metadata: row
            .try_get::<Option<String>, _>("metadata")
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok()),
    }))
}

/// Metadata only (no bytes) for `hash`, or `None` when absent.
pub(crate) async fn blob_info(
    pool: &SqlitePool,
    hash: &str,
) -> Result<Option<BlobInfo>, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let row = sqlx::query(
        "SELECT hash, mime, size, created_at, name, metadata FROM media_blob WHERE hash = ?",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(info_from_row))
}

/// Records that `session_id`'s `message_id` references each hash
/// (upstream `recordRefs`). Idempotent per (session, message, hash).
pub(crate) async fn record_blob_refs(
    pool: &SqlitePool,
    session_id: &str,
    message_id: &str,
    seq: Option<i64>,
    hashes: &[String],
) -> Result<(), StoreError> {
    if hashes.is_empty() {
        return Ok(());
    }
    ensure_schema(pool).await?;
    for hash in hashes {
        sqlx::query(
            "INSERT OR IGNORE INTO blob_ref (session_id, message_id, blob_hash, seq) VALUES (?, ?, ?, ?)",
        )
        .bind(session_id)
        .bind(message_id)
        .bind(hash)
        .bind(seq)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Whether any session message still references `hash` (upstream
/// `referenced` exists-check gating media reads and blob deletes).
pub(crate) async fn blob_is_referenced(pool: &SqlitePool, hash: &str) -> Result<bool, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let row = sqlx::query("SELECT 1 AS found FROM blob_ref WHERE blob_hash = ? LIMIT 1")
        .bind(hash)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

/// Drops every reference owned by `session_id` (session delete).
pub(crate) async fn release_blob_refs_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<(), StoreError> {
    ensure_schema(pool).await?;
    sqlx::query("DELETE FROM blob_ref WHERE session_id = ?")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drops references at or after rollout ordinal `seq` (revert).
pub(crate) async fn release_blob_refs_from(
    pool: &SqlitePool,
    session_id: &str,
    seq: i64,
) -> Result<(), StoreError> {
    ensure_schema(pool).await?;
    sqlx::query("DELETE FROM blob_ref WHERE session_id = ? AND seq IS NOT NULL AND seq >= ?")
        .bind(session_id)
        .bind(seq)
        .execute(pool)
        .await?;
    Ok(())
}

/// Rebuilds `session_id`'s references from its rollout file
/// (fork/import resync): scans user message image parts naming
/// `media:{hash}` refs and records them under their message ids.
pub(crate) async fn sync_blob_refs_from_rollout(
    pool: &SqlitePool,
    harness_root: &std::path::Path,
    session_id: &str,
) -> Result<(), StoreError> {
    ensure_schema(pool).await?;
    sqlx::query("DELETE FROM blob_ref WHERE session_id = ?")
        .bind(session_id)
        .execute(pool)
        .await?;
    let Some(path) = crate::rollout::find_rollout(harness_root, session_id) else {
        return Ok(());
    };
    let lines = crate::rollout::read_rollout(&path);
    for (index, line) in lines.iter().enumerate() {
        let ordinal = line.ordinal.unwrap_or(index as u64 + 1) as i64;
        let crate::rollout::RolloutItem::ResponseItem { payload, .. } = &line.item else {
            continue;
        };
        let crate::rollout::ResponseItemPayload::Message {
            id, role, content, ..
        } = payload
        else {
            continue;
        };
        if role != "user" {
            continue;
        }
        let mut hashes: Vec<String> = Vec::new();
        if let serde_json::Value::Array(blocks) = content {
            for block in blocks {
                if block.get("type").and_then(serde_json::Value::as_str) != Some("image") {
                    continue;
                }
                if let Some(hash) = block
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|url| url.strip_prefix("media:"))
                {
                    hashes.push(hash.to_string());
                }
            }
        }
        if hashes.is_empty() {
            continue;
        }
        let message_id = id.clone().unwrap_or_else(|| format!("m{ordinal}"));
        record_blob_refs(pool, session_id, &message_id, Some(ordinal), &hashes).await?;
    }
    Ok(())
}

/// Deletes the blob named `hash`. Returns whether a row was removed.
/// Callers gate on [`blob_is_referenced`] for the upstream in-use
/// refusal (see module docs).
pub(crate) async fn delete_blob(pool: &SqlitePool, hash: &str) -> Result<bool, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let removed = sqlx::query("DELETE FROM media_blob WHERE hash = ?")
        .bind(hash)
        .execute(pool)
        .await?;
    Ok(removed.rows_affected() > 0)
}

/// Outcome of [`delete_blob_if_unreferenced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobDelete {
    Deleted,
    NotFound,
    Referenced,
}

/// Deletes `hash` only when no `blob_ref` row references it,
/// atomically in one immediate transaction (upstream `remove`
/// InUseError check inside the write transaction).
pub(crate) async fn delete_blob_if_unreferenced(
    pool: &SqlitePool,
    hash: &str,
) -> Result<BlobDelete, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let mut tx = crate::begin_immediate(pool).await?;
    let referenced = sqlx::query("SELECT 1 AS found FROM blob_ref WHERE blob_hash = ? LIMIT 1")
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
    if referenced.is_some() {
        tx.rollback().await?;
        return Ok(BlobDelete::Referenced);
    }
    let removed = sqlx::query("DELETE FROM media_blob WHERE hash = ?")
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(if removed.rows_affected() > 0 {
        BlobDelete::Deleted
    } else {
        BlobDelete::NotFound
    })
}

/// Newest-first page of blobs, optionally filtered to a literal
/// case-sensitive mime prefix (upstream `Blob.ListQuery.mime`).
/// `limit` defaults to [`LIST_DEFAULT_LIMIT`] and is clamped to
/// `1..=LIST_MAX_LIMIT`; `offset` walks the same ordering.
pub(crate) async fn list_blobs(
    pool: &SqlitePool,
    mime: Option<&str>,
    limit: Option<usize>,
    offset: usize,
) -> Result<Vec<BlobInfo>, StoreError> {
    ensure_schema(pool).await?;
    let limit = limit.unwrap_or(LIST_DEFAULT_LIMIT).clamp(1, LIST_MAX_LIMIT) as i64;
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    // `substr(..., 1, length(?)) = ?` is upstream's literal,
    // case-sensitive prefix match — `LIKE` would fold ASCII case and
    // treat `%`/`_` in the prefix as wildcards.
    let rows = match mime {
        Some(prefix) => {
            sqlx::query(
                r#"
                SELECT hash, mime, size, created_at, name, metadata FROM media_blob
                WHERE substr(mime, 1, length(?)) = ?
                ORDER BY created_at DESC, hash ASC
                LIMIT ? OFFSET ?
                "#,
            )
            .bind(prefix)
            .bind(prefix)
            .bind(limit)
            .bind(offset)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query(
                r#"
                SELECT hash, mime, size, created_at, name, metadata FROM media_blob
                ORDER BY created_at DESC, hash ASC
                LIMIT ? OFFSET ?
                "#,
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows.iter().map(info_from_row).collect())
}

fn info_from_row(row: &sqlx::sqlite::SqliteRow) -> BlobInfo {
    BlobInfo {
        hash: row.try_get::<String, _>("hash").unwrap_or_default(),
        mime: row.try_get::<String, _>("mime").unwrap_or_default(),
        size: row.try_get::<i64, _>("size").unwrap_or(0),
        created_at: row.try_get::<i64, _>("created_at").unwrap_or(0),
        deduplicated: false,
        name: row.try_get::<Option<String>, _>("name").ok().flatten(),
        metadata: row
            .try_get::<Option<String>, _>("metadata")
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok()),
    }
}

/// Updates client-owned name/metadata (upstream `Blob.update`): outer
/// `None` leaves the field unchanged, inner `None` clears it. Bytes and
/// sniffed facts never change.
pub(crate) async fn update_blob_meta(
    pool: &SqlitePool,
    hash: &str,
    name: Option<Option<&str>>,
    metadata: Option<Option<&Value>>,
) -> Result<Option<BlobInfo>, StoreError> {
    validate_hash(hash)?;
    ensure_schema(pool).await?;
    let mut tx = crate::begin_immediate(pool).await?;
    let row = sqlx::query("SELECT name, metadata FROM media_blob WHERE hash = ?")
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    let new_name: Option<String> = match name {
        Some(Some(value)) => Some(value.to_string()),
        Some(None) => None,
        None => row.try_get::<Option<String>, _>("name").ok().flatten(),
    };
    let new_metadata: Option<String> = match metadata {
        Some(Some(value)) => Some(serde_json::to_string(value).unwrap_or_default()),
        Some(None) => None,
        None => row.try_get::<Option<String>, _>("metadata").ok().flatten(),
    };
    sqlx::query("UPDATE media_blob SET name = ?, metadata = ? WHERE hash = ?")
        .bind(&new_name)
        .bind(&new_metadata)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    blob_info(pool, hash).await
}

/// Sniff a media type from leading magic bytes: a faithful port of
/// upstream `detectMediaType` (`packages/ai/src/utils/media-type.ts`),
/// including its deliberate omissions (no text sniffing; a UTF-16LE BOM
/// is *not* text). Returns `None` for anything unrecognized so callers
/// can fall back to a claimed type or `application/octet-stream`.
pub fn detect_media_type(bytes: &[u8]) -> Option<&'static str> {
    let starts_with = |prefix: &[u8]| bytes.starts_with(prefix);
    let ascii_eq = |start: usize, end: usize, expected: &[u8]| -> bool {
        bytes.len() >= end && &bytes[start..end] == expected
    };

    if starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && ascii_eq(0, 4, b"RIFF") {
        if ascii_eq(8, 12, b"WEBP") {
            return Some("image/webp");
        }
        if ascii_eq(8, 12, b"WAVE") {
            return Some("audio/wav");
        }
        if ascii_eq(8, 12, b"AVI ") {
            return Some("video/x-msvideo");
        }
    }
    if bytes.len() >= 12
        && ascii_eq(0, 4, b"FORM")
        && (ascii_eq(8, 12, b"AIFF") || ascii_eq(8, 12, b"AIFC"))
    {
        return Some("audio/aiff");
    }
    if starts_with(b"%PDF") {
        return Some("application/pdf");
    }
    if bytes.len() >= 12 && ascii_eq(4, 8, b"ftyp") {
        // AVIF, HEIC, QuickTime and M4A share MP4's container; the major
        // brand tells them apart, and generic HEIF brands list `avif` /
        // `avis` among the compatible brands after the minor version.
        let brand = &bytes[8..12];
        let box_end = u32::from_be_bytes(bytes[0..4].try_into().unwrap_or([0; 4])) as usize;
        let box_end = box_end.min(bytes.len());
        let mut compatible_has_avif = false;
        if box_end > 16 {
            let mut index = 16;
            while index + 4 <= box_end {
                if &bytes[index..index + 4] == b"avif" || &bytes[index..index + 4] == b"avis" {
                    compatible_has_avif = true;
                }
                index += 4;
            }
        }
        let generic = brand == b"mif1" || brand == b"msf1";
        if brand == b"avif" || brand == b"avis" || (generic && compatible_has_avif) {
            return Some("image/avif");
        }
        if generic || matches!(brand, b"heic" | b"heix" | b"hevc" | b"hevx") {
            return Some("image/heic");
        }
        if brand == b"qt  " {
            return Some("video/quicktime");
        }
        if brand == b"M4A " {
            return Some("audio/mp4");
        }
        return Some("video/mp4");
    }
    // EBML header; its DocType element (ID 0x4282) names WebM or Matroska
    // within the first few dozen bytes (upstream searches bytes 4..64).
    if starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let window_end = bytes.len().min(64);
        let window = if window_end > 4 {
            &bytes[4..window_end]
        } else {
            &[]
        };
        const DOC_TYPE_MATROSKA: [u8; 11] = [
            0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k', b'a',
        ];
        return Some(
            if window
                .windows(DOC_TYPE_MATROSKA.len())
                .any(|w| w == DOC_TYPE_MATROSKA)
            {
                "video/x-matroska"
            } else {
                "video/webm"
            },
        );
    }
    // ID3v2 tag: "ID3" and a major version of 2 to 4.
    if starts_with(b"ID3") && bytes.len() >= 4 && (2..=4).contains(&bytes[3]) {
        return Some("audio/mpeg");
    }
    if bytes.len() >= 3 && bytes[0] == 0xff {
        // AAC ADTS: a 12-bit sync and layer bits `00`.
        if bytes[1] & 0xf6 == 0xf0 {
            return Some("audio/aac");
        }
        // MPEG audio Layer II or III frame: an 11-bit sync, a defined
        // version and a valid bitrate and sample rate. Layer I is left
        // out because its header matches a UTF-16LE byte order mark.
        let layer = (bytes[1] >> 1) & 0x03;
        if bytes[1] & 0xe0 == 0xe0
            && (bytes[1] >> 3) & 0x03 != 1
            && (layer == 1 || layer == 2)
            && bytes[2] >> 4 != 0x0f
            && (bytes[2] >> 2) & 0x03 != 0x03
        {
            return Some("audio/mpeg");
        }
    }
    // An Ogg page; a Theora identification header in the first packet
    // marks video.
    if starts_with(&[0x4f, 0x67, 0x67, 0x53, 0x00]) {
        return Some(if ascii_eq(28, 35, b"\x80theora") {
            "video/ogg"
        } else {
            "audio/ogg"
        });
    }
    if starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatStore;
    use std::collections::HashSet;

    async fn open_store(dir: &tempfile::TempDir) -> ChatStore {
        ChatStore::open(dir.path()).await.unwrap()
    }

    async fn row_count(store: &ChatStore) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM media_blob")
            .fetch_one(&store.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn put_get_round_trip_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;

        let first = store.put_blob(b"hello", Some("text/plain")).await.unwrap();
        // sha256("hello"), the well-known test vector.
        assert_eq!(
            first.hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(first.hash, blob_hash(b"hello"));
        assert_eq!(first.mime, "text/plain");
        assert_eq!(first.size, 5);
        assert!(first.created_at > 0);
        assert!(!first.deduplicated);

        // Same bytes, different claimed mime: dedup hits, the first
        // writer's row (mime and created_at) is returned unchanged.
        let second = store
            .put_blob(b"hello", Some("application/octet-stream"))
            .await
            .unwrap();
        assert_eq!(second.hash, first.hash);
        assert!(second.deduplicated);
        assert_eq!(second.mime, "text/plain");
        assert_eq!(second.created_at, first.created_at);
        assert_eq!(row_count(&store).await, 1);

        let info = store.blob_info(&first.hash).await.unwrap().unwrap();
        assert_eq!(info.size, 5);
        assert!(!info.deduplicated);

        let got = store.get_blob(&first.hash).await.unwrap().unwrap();
        assert_eq!(got.data, b"hello");
        assert_eq!(got.mime, "text/plain");
        assert_eq!(got.info().hash, first.hash);

        // The empty blob is a valid distinct hash (sha256 of nothing).
        let empty = store.put_blob(b"", None).await.unwrap();
        assert_eq!(
            empty.hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(empty.size, 0);
        assert!(!empty.deduplicated);
        let got_empty = store.get_blob(&empty.hash).await.unwrap().unwrap();
        assert!(got_empty.data.is_empty());
        assert_eq!(row_count(&store).await, 2);
        store.close().await;
    }

    #[tokio::test]
    async fn mime_sniffing_wins_over_claimed_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;

        // (bytes, claimed, expected) — each payload is made unique with a
        // trailing salt byte so dedup cannot mask a sniffing mistake.
        // Sniffed types mirror upstream `detectMediaType` cases.
        let cases: Vec<(Vec<u8>, Option<&str>, &str)> = vec![
            (
                vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1],
                Some("image/jpeg"),
                "image/png",
            ),
            (
                vec![0xff, 0xd8, 0xff, 0xe0, 2],
                Some("image/png"),
                "image/jpeg",
            ),
            (b"GIF89a\x03".to_vec(), None, "image/gif"),
            (b"RIFF\x04\x00\x00\x00WEBP\x04".to_vec(), None, "image/webp"),
            (b"RIFF\x04\x00\x00\x00WAVE\x05".to_vec(), None, "audio/wav"),
            (
                b"%PDF-1.7\x06".to_vec(),
                Some("text/plain"),
                "application/pdf",
            ),
            // MP4 container: box size 24, "ftyp", major brand "isom".
            (
                b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00isom".to_vec(),
                None,
                "video/mp4",
            ),
            (b"ID3\x04\x00\x07".to_vec(), None, "audio/mpeg"),
            (b"fLaC\x08".to_vec(), None, "audio/flac"),
            (b"OggS\x00\x02\x09".to_vec(), None, "audio/ogg"),
            // EBML without a Matroska DocType reads as WebM.
            (vec![0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x0a], None, "video/webm"),
            // Unknown bytes: claimed mime is the fallback...
            (vec![1, 2, 3, 0x0b], Some("text/plain"), "text/plain"),
            // ...and with no claim (or a blank one) octet-stream is.
            (vec![1, 2, 3, 0x0c], None, "application/octet-stream"),
            (vec![1, 2, 3, 0x0d], Some("  "), "application/octet-stream"),
            // Plain text is not sniffed upstream, UTF-16LE neither.
            (
                b"just some text\x0e".to_vec(),
                None,
                "application/octet-stream",
            ),
            (
                vec![0xff, 0xfe, b'a', 0x00, 0x0f],
                None,
                "application/octet-stream",
            ),
        ];
        for (payload, claimed, expected) in &cases {
            let info = store.put_blob(payload, *claimed).await.unwrap();
            assert_eq!(info.mime, *expected, "payload {payload:02x?}");
            let got = store.get_blob(&info.hash).await.unwrap().unwrap();
            assert_eq!(got.mime, *expected);
            assert_eq!(got.data, *payload);
        }
        assert_eq!(row_count(&store).await, cases.len() as i64);
        store.close().await;
    }

    #[tokio::test]
    async fn missing_and_invalid_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let absent = "0".repeat(64);

        assert!(store.get_blob(&absent).await.unwrap().is_none());
        assert!(store.blob_info(&absent).await.unwrap().is_none());
        assert!(!store.delete_blob(&absent).await.unwrap());

        // Malformed hashes are rejected, not treated as absent:
        // too short, non-hex, and uppercase hex (upstream's pattern is
        // lowercase-only).
        for bad in ["xyz", "", &"a".repeat(63), &"A".repeat(64), &"g".repeat(64)] {
            assert!(
                matches!(store.get_blob(bad).await, Err(StoreError::Invalid(_))),
                "get_blob({bad:?})"
            );
            assert!(matches!(
                store.blob_info(bad).await,
                Err(StoreError::Invalid(_))
            ));
            assert!(matches!(
                store.delete_blob(bad).await,
                Err(StoreError::Invalid(_))
            ));
        }
        store.close().await;
    }

    #[tokio::test]
    async fn delete_removes_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;

        let info = store
            .put_blob(b"delete me please", Some("text/plain"))
            .await
            .unwrap();
        assert!(store.delete_blob(&info.hash).await.unwrap());
        assert!(store.blob_info(&info.hash).await.unwrap().is_none());
        assert!(store.get_blob(&info.hash).await.unwrap().is_none());
        assert!(!store.delete_blob(&info.hash).await.unwrap());
        assert_eq!(row_count(&store).await, 0);

        // Re-putting after deletion stores a fresh (non-deduped) row.
        let again = store
            .put_blob(b"delete me please", Some("text/plain"))
            .await
            .unwrap();
        assert_eq!(again.hash, info.hash);
        assert!(!again.deduplicated);
        store.close().await;
    }

    #[tokio::test]
    async fn list_newest_first_mime_prefix_and_pagination() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;

        // Unknown (unsniffable) bytes take their mime from the claim.
        let mut hashes = Vec::new();
        for (payload, mime) in [
            (&b"alpha one"[..], "image/png"),
            (&b"bravo two"[..], "text/plain"),
            (&b"charlie 3"[..], "image/png"),
            (&b"delta four"[..], "image/jpeg"),
            (&b"echo five!"[..], "text/plain"),
        ] {
            hashes.push(store.put_blob(payload, Some(mime)).await.unwrap().hash);
        }

        // Force distinct created_at values so newest-first is exact
        // (sequential puts can share a millisecond).
        for (index, hash) in hashes.iter().enumerate() {
            sqlx::query("UPDATE media_blob SET created_at = ? WHERE hash = ?")
                .bind(1_000 + index as i64)
                .bind(hash)
                .execute(&store.pool)
                .await
                .unwrap();
        }

        let all: Vec<String> = store
            .list_blobs(None, None, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|blob| blob.hash)
            .collect();
        let mut expected = hashes.clone();
        expected.reverse();
        assert_eq!(all, expected, "newest first");

        // Literal, case-sensitive mime prefix (upstream semantics):
        // "IMAGE/" matches nothing and "%" is not a wildcard.
        let images = store.list_blobs(Some("image/"), None, 0).await.unwrap();
        let image_hashes: HashSet<&str> = images.iter().map(|b| b.hash.as_str()).collect();
        assert_eq!(
            image_hashes,
            HashSet::from([hashes[0].as_str(), hashes[2].as_str(), hashes[3].as_str()])
        );
        assert!(images.iter().all(|b| b.mime.starts_with("image/")));
        assert!(
            store
                .list_blobs(Some("IMAGE/"), None, 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_blobs(Some("image/%"), None, 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .list_blobs(Some("image/png"), None, 0)
                .await
                .unwrap()
                .len(),
            2
        );

        // Offset pagination partitions the full ordering.
        let page = |offset: usize| {
            let store = &store;
            async move {
                store
                    .list_blobs(None, Some(2), offset)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|blob| blob.hash)
                    .collect::<Vec<_>>()
            }
        };
        let (p0, p1, p2) = (page(0).await, page(2).await, page(4).await);
        assert_eq!((p0.len(), p1.len(), p2.len()), (2, 2, 1));
        let mut joined: Vec<String> = Vec::new();
        joined.extend(p0);
        joined.extend(p1);
        joined.extend(p2);
        assert_eq!(joined, expected);
        assert!(store.list_blobs(None, Some(2), 5).await.unwrap().is_empty());
        // A zero limit clamps to a single row rather than erroring.
        assert_eq!(store.list_blobs(None, Some(0), 0).await.unwrap().len(), 1);
        store.close().await;
    }

    #[tokio::test]
    async fn list_defaults_to_fifty() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        for index in 0..55 {
            store
                .put_blob(format!("blob number {index}").as_bytes(), None)
                .await
                .unwrap();
        }
        assert_eq!(row_count(&store).await, 55);
        assert_eq!(store.list_blobs(None, None, 0).await.unwrap().len(), 50);
        assert_eq!(store.list_blobs(None, None, 50).await.unwrap().len(), 5);
        store.close().await;
    }

    #[tokio::test]
    async fn oversized_blob_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;

        let oversized = vec![0u8; MAX_BLOB_BYTES + 1];
        let error = store.put_blob(&oversized, None).await.unwrap_err();
        assert!(
            matches!(error, StoreError::Invalid(ref message) if message.contains("exceeds")),
            "error: {error:?}"
        );
        // Nothing was stored. (List first: it creates the schema lazily,
        // which the rejected put never reached.)
        assert!(store.list_blobs(None, None, 0).await.unwrap().is_empty());
        assert_eq!(row_count(&store).await, 0);
        store.close().await;
    }
}
