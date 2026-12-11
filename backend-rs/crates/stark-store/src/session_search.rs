//! Session full-text search store (upstream `sqlite_fts` flag surface).
//!
//! Mirrors the upstream OpenCode session search (`vendor/opencode`:
//! `search.ts`, `search-index.ts`, `search-build.ts`): a background-built
//! SQLite FTS index over session titles plus message text, searched with
//! bm25 ranking and snippet excerpts. The upstream index is per-source
//! (one title row + one row per message) and kept current by triggers on
//! the source tables; Stark's SQLite `messages` table is a projection of
//! the canonical rollout JSONL, so this module instead keeps one row per
//! session and (re)builds it on demand from the `chats`/`messages` tables.
//! Callers spawn `rebuild_all` as a background task; nothing here wires
//! it into the server.
//!
//! FTS5 availability: verified in the bundled sqlx SQLite build. The
//! `fts5_virtual_table_is_creatable` test probes by creating (and
//! dropping) a virtual table against a real `ChatStore` pool, and
//! [`ensure_schema`] likewise tries the FTS5 table first. Only if that
//! creation fails (e.g. a SQLite built with `SQLITE_OMIT_FTS5`) does the
//! module fall back to a plain `session_fts` table with the same columns
//! plus an in-Rust term scan ([`SearchMode::Fallback`]); the fallback is
//! a divergence from upstream, which surfaces `IndexUnavailableError`
//! when FTS5 is missing.
//!
//! Other deliberate divergences from upstream:
//! - Empty/whitespace queries return no hits. Upstream lists recent
//!   sessions for an empty query (`listSessions` in `search.ts`); that
//!   branch belongs to the route layer, not this store API.
//! - Plain queries are sanitized to quoted terms joined by `AND`: every
//!   term must appear (in title or body). Upstream's plain fallback joins
//!   terms with `OR` and preserves raw FTS syntax when the query contains
//!   `"`, `*` or `AND`/`OR`/`NOT`; Stark quotes and drops those so user
//!   input can never smuggle FTS operators into the `MATCH` expression.
//! - `rank` is the FTS5 `bm25()` score (lower is more relevant) in FTS5
//!   mode and the negated term score in fallback mode; ascending order
//!   is best-first in both.

use std::collections::HashSet;

use sqlx::{Row, SqlitePool};

use crate::StoreError;

/// Characters indexed per message, mirroring upstream `MaxText`.
const MAX_TEXT_PER_MESSAGE: usize = 64 * 1024;
/// Characters of context on each side of a generated snippet.
const SNIPPET_CONTEXT: usize = 120;
/// Internal wake prompts persisted as user messages; never indexed
/// (same exclusion as `ChatStore::history`).
const INTERNAL_PREFIXES: [&str; 3] = ["[AGENT RESULT]", "[GROUP RESULT]", "[DELEGATION RESULT]"];
/// Extra-letter ASCII folds applied to indexed text and queries, matching
/// upstream `search-index.ts` (`foldText`) on top of the tokenizer's own
/// `remove_diacritics`: "hóa đơn" indexes and searches as "hoa don".
const FOLDS: [(&str, &str); 20] = [
    ("đ", "d"),
    ("Đ", "D"),
    ("ð", "d"),
    ("Ð", "D"),
    ("ł", "l"),
    ("Ł", "L"),
    ("ø", "o"),
    ("Ø", "O"),
    ("ħ", "h"),
    ("Ħ", "H"),
    ("ı", "i"),
    ("ŋ", "n"),
    ("Ŋ", "N"),
    ("ß", "ss"),
    ("æ", "ae"),
    ("Æ", "AE"),
    ("œ", "oe"),
    ("Œ", "OE"),
    ("þ", "th"),
    ("Þ", "TH"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    /// `session_fts` is an FTS5 virtual table.
    Fts5,
    /// `session_fts` is a plain table; search is an in-Rust term scan.
    Fallback,
}

/// One ranked session search hit.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHit {
    pub session_id: String,
    pub title: String,
    pub snippet: String,
    /// `bm25()` score (FTS5 mode) or negated term score (fallback);
    /// lower is more relevant, hits are best-first.
    pub rank: f64,
}

/// Creates `session_search_state` and `session_fts` if needed and returns
/// the active search mode. FTS5 is tried first; on failure a plain table
/// with the same name/columns is created so callers never branch on DDL.
pub(crate) async fn ensure_schema(pool: &SqlitePool) -> Result<SearchMode, StoreError> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS session_search_state (
            session_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            message_count INTEGER NOT NULL DEFAULT 0,
            content_hash TEXT NOT NULL DEFAULT '',
            indexed_at TEXT NOT NULL DEFAULT ''
        )
        "#,
    )
    .execute(pool)
    .await?;
    if let Some(mode) = detect_mode(pool).await? {
        return Ok(mode);
    }
    let created = sqlx::query(
        "CREATE VIRTUAL TABLE session_fts USING fts5(
            session_id UNINDEXED, title, body,
            tokenize='porter unicode61 remove_diacritics 2'
        )",
    )
    .execute(pool)
    .await;
    match created {
        Ok(_) => Ok(SearchMode::Fts5),
        Err(_) => {
            // Another connection may have won the race and created the
            // virtual table; only fall back when truly absent.
            if let Some(mode) = detect_mode(pool).await? {
                return Ok(mode);
            }
            sqlx::query(
                r#"
                CREATE TABLE IF NOT EXISTS session_fts (
                    session_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    body TEXT NOT NULL DEFAULT ''
                )
                "#,
            )
            .execute(pool)
            .await?;
            Ok(SearchMode::Fallback)
        }
    }
}

async fn detect_mode(pool: &SqlitePool) -> Result<Option<SearchMode>, StoreError> {
    let sql: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'session_fts'",
    )
    .fetch_optional(pool)
    .await?;
    Ok(sql.map(|definition| {
        if definition.to_ascii_lowercase().contains("using fts5") {
            SearchMode::Fts5
        } else {
            SearchMode::Fallback
        }
    }))
}

/// Probes FTS5 availability by creating and dropping a throwaway virtual
/// table. Test-only: production code probes implicitly by attempting the
/// real `session_fts` creation in [`ensure_schema`].
#[cfg(test)]
pub(crate) async fn fts5_available(pool: &SqlitePool) -> Result<bool, StoreError> {
    sqlx::query("DROP TABLE IF EXISTS session_fts_probe")
        .execute(pool)
        .await?;
    match sqlx::query(
        "CREATE VIRTUAL TABLE session_fts_probe USING fts5(session_id UNINDEXED, title, body)",
    )
    .execute(pool)
    .await
    {
        Ok(_) => {
            sqlx::query("DROP TABLE session_fts_probe")
                .execute(pool)
                .await?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// (Re)indexes one session from its `chats.title` and `messages` rows.
/// Returns `true` when the stored row was rewritten, `false` when the
/// session is unknown (stale index rows are pruned) or unchanged since
/// the last index (per-session message count + content hash match).
pub(crate) async fn rebuild_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, StoreError> {
    crate::validate_chat_id(session_id)?;
    ensure_schema(pool).await?;

    let title_row = sqlx::query("SELECT title FROM chats WHERE id = ?")
        .bind(session_id)
        .fetch_optional(pool)
        .await?;
    let Some(title_row) = title_row else {
        remove_session(pool, session_id).await?;
        return Ok(false);
    };
    let title: String = title_row
        .try_get::<Option<String>, _>("title")
        .ok()
        .flatten()
        .unwrap_or_default();

    let rows = sqlx::query(
        "SELECT role, content FROM messages \
         WHERE chat_id = ? AND is_trace = 0 \
         ORDER BY timestamp ASC, rowid ASC",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut indexed: Vec<(String, String)> = Vec::with_capacity(rows.len());
    for row in rows {
        indexed.push((
            row.try_get::<Option<String>, _>("role")
                .ok()
                .flatten()
                .unwrap_or_default(),
            row.try_get::<Option<String>, _>("content")
                .ok()
                .flatten()
                .unwrap_or_default(),
        ));
    }
    let texts = extract_indexed_texts(&indexed);
    let folded_title = fold_text(&title);
    let folded_texts: Vec<String> = texts.iter().map(|text| fold_text(text)).collect();
    let body = folded_texts.join("\n\n");
    let message_count = folded_texts.len() as i64;
    let hash = content_hash(&folded_title, &folded_texts);

    let mut tx = crate::begin_immediate(pool).await?;
    let existing = sqlx::query(
        "SELECT message_count, content_hash FROM session_search_state WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?;
    let unchanged = existing.as_ref().is_some_and(|row| {
        row.try_get::<i64, _>("message_count").unwrap_or(-1) == message_count
            && row.try_get::<String, _>("content_hash").unwrap_or_default() == hash
    });
    if unchanged {
        let present: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM session_fts WHERE session_id = ? LIMIT 1")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?;
        if present.is_some() {
            tx.commit().await?;
            return Ok(false);
        }
    }

    sqlx::query("DELETE FROM session_fts WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO session_fts (session_id, title, body) VALUES (?, ?, ?)")
        .bind(session_id)
        .bind(&folded_title)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO session_search_state (session_id, title, message_count, content_hash, indexed_at)
        VALUES (?, ?, ?, ?, ?)
        ON CONFLICT(session_id) DO UPDATE SET
            title = excluded.title,
            message_count = excluded.message_count,
            content_hash = excluded.content_hash,
            indexed_at = excluded.indexed_at
        "#,
    )
    .bind(session_id)
    .bind(&title)
    .bind(message_count)
    .bind(&hash)
    .bind(crate::now_iso())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Full background rebuild over every chat: idempotent, replaces
/// per-session rows only when their content changed, and prunes rows for
/// chats that no longer exist. Returns how many sessions were rewritten.
/// Safe to run in a spawned task; callers own scheduling/cancellation.
pub(crate) async fn rebuild_all(pool: &SqlitePool) -> Result<usize, StoreError> {
    ensure_schema(pool).await?;
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM chats ORDER BY id ASC")
        .fetch_all(pool)
        .await?;
    let mut rewritten = 0usize;
    for id in &ids {
        if rebuild_session(pool, id).await? {
            rewritten += 1;
        }
    }
    let mut tx = crate::begin_immediate(pool).await?;
    sqlx::query("DELETE FROM session_fts WHERE session_id NOT IN (SELECT id FROM chats)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM session_search_state \
         WHERE session_id NOT IN (SELECT id FROM chats)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rewritten)
}

/// Searches indexed sessions. The query is sanitized to quoted terms
/// joined by `AND` (see module docs); an empty term list or `limit == 0`
/// yields no hits. In FTS5 mode this is a `MATCH` with `bm25()` ordering
/// (title weight 3.0, body 1.0) and `snippet()` excerpts; any MATCH
/// error degrades to the fallback scan instead of failing.
pub(crate) async fn search_sessions(
    pool: &SqlitePool,
    query: &str,
    limit: usize,
) -> Result<Vec<SessionHit>, StoreError> {
    let terms = sanitize_terms(query);
    if terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let limit = limit.min(100) as i64;
    let mode = ensure_schema(pool).await?;
    if mode == SearchMode::Fts5 {
        match search_fts5(pool, &terms, limit).await {
            Ok(hits) => return Ok(hits),
            Err(_) => return scan_fallback(pool, &terms, limit).await,
        }
    }
    scan_fallback(pool, &terms, limit).await
}

async fn search_fts5(
    pool: &SqlitePool,
    terms: &[String],
    limit: i64,
) -> Result<Vec<SessionHit>, sqlx::Error> {
    let expression = terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ");
    // Columns: session_id UNINDEXED (0), title (1), body (2).
    let rows = sqlx::query(
        r#"
        SELECT session_fts.session_id AS session_id,
               COALESCE(chats.title, session_fts.title) AS title,
               session_fts.body AS body,
               bm25(session_fts, 0.0, 3.0, 1.0) AS rank,
               snippet(session_fts, 1, '<b>', '</b>', '…', 24) AS title_snippet,
               snippet(session_fts, 2, '<b>', '</b>', '…', 24) AS body_snippet
        FROM session_fts
        LEFT JOIN chats ON chats.id = session_fts.session_id
        WHERE session_fts MATCH ?
        ORDER BY rank ASC, session_id ASC
        LIMIT ?
        "#,
    )
    .bind(&expression)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let session_id = row
            .try_get::<Option<String>, _>("session_id")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title = row
            .try_get::<Option<String>, _>("title")
            .ok()
            .flatten()
            .unwrap_or_default();
        let body = row
            .try_get::<Option<String>, _>("body")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title_snippet = strip_snippet_markers(
            &row.try_get::<Option<String>, _>("title_snippet")
                .ok()
                .flatten()
                .unwrap_or_default(),
        );
        let body_snippet = strip_snippet_markers(
            &row.try_get::<Option<String>, _>("body_snippet")
                .ok()
                .flatten()
                .unwrap_or_default(),
        );
        let snippet = if contains_any_term(&body_snippet, terms) {
            body_snippet
        } else if contains_any_term(&title_snippet, terms) {
            title_snippet
        } else if !body_snippet.is_empty() {
            body_snippet
        } else if !title_snippet.is_empty() {
            title_snippet
        } else if contains_any_term(&body, terms) {
            make_snippet(&body, terms)
        } else {
            make_snippet(&title, terms)
        };
        hits.push(SessionHit {
            session_id,
            title: if title.trim().is_empty() {
                "(untitled)".to_string()
            } else {
                title
            },
            snippet,
            rank: row.try_get::<f64, _>("rank").unwrap_or(0.0),
        });
    }
    Ok(hits)
}

/// Fallback scan over the plain `session_fts` table (also used when an
/// FTS5 `MATCH` somehow errors): every term must appear in the title or
/// body (AND), scored by term occurrences with title matches weighted 3x.
async fn scan_fallback(
    pool: &SqlitePool,
    terms: &[String],
    limit: i64,
) -> Result<Vec<SessionHit>, StoreError> {
    let rows = sqlx::query("SELECT session_id, title, body FROM session_fts")
        .fetch_all(pool)
        .await?;
    let lowered_terms: Vec<String> = terms.iter().map(|term| term.to_lowercase()).collect();
    let mut scored: Vec<(i64, String, String, String)> = Vec::new();
    for row in rows {
        let session_id = row
            .try_get::<Option<String>, _>("session_id")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title = row
            .try_get::<Option<String>, _>("title")
            .ok()
            .flatten()
            .unwrap_or_default();
        let body = row
            .try_get::<Option<String>, _>("body")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title_lower = title.to_lowercase();
        let body_lower = body.to_lowercase();
        let mut score: i64 = 0;
        let mut matches = true;
        for term in &lowered_terms {
            let in_title = count_occurrences(&title_lower, term);
            let in_body = count_occurrences(&body_lower, term);
            if in_title == 0 && in_body == 0 {
                matches = false;
                break;
            }
            score += (in_title as i64) * 3 + in_body as i64;
        }
        if matches {
            scored.push((score, session_id, title, body));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit.max(0) as usize);

    Ok(scored
        .into_iter()
        .map(|(score, session_id, title, body)| {
            let snippet = if contains_any_term(&body, terms) {
                make_snippet(&body, terms)
            } else {
                make_snippet(&title, terms)
            };
            SessionHit {
                title: if title.trim().is_empty() {
                    "(untitled)".to_string()
                } else {
                    title
                },
                snippet,
                session_id,
                rank: -(score as f64),
            }
        })
        .collect())
}

/// Removes a session's index and state rows. Returns whether anything
/// was removed.
pub(crate) async fn remove_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<bool, StoreError> {
    crate::validate_chat_id(session_id)?;
    ensure_schema(pool).await?;
    let mut tx = crate::begin_immediate(pool).await?;
    let removed = sqlx::query("DELETE FROM session_fts WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    let state_removed = sqlx::query("DELETE FROM session_search_state WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(removed.rows_affected() > 0 || state_removed.rows_affected() > 0)
}

/// Patches the indexed title without a full reindex. The canonical title
/// lives in `chats.title` (callers update it there first); the stored
/// content hash still covers the old title, so the next
/// [`rebuild_session`] notices the drift and rewrites the row. Returns
/// `false` when the session is not indexed yet.
pub(crate) async fn rename_session(
    pool: &SqlitePool,
    session_id: &str,
    title: &str,
) -> Result<bool, StoreError> {
    crate::validate_chat_id(session_id)?;
    ensure_schema(pool).await?;
    let mut tx = crate::begin_immediate(pool).await?;
    let updated = sqlx::query("UPDATE session_fts SET title = ? WHERE session_id = ?")
        .bind(fold_text(title))
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE session_search_state SET title = ? WHERE session_id = ?")
        .bind(title)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(updated.rows_affected() > 0)
}

/// Indexable message texts in stored order: user and assistant/agent
/// text only, truncated to [`MAX_TEXT_PER_MESSAGE`] chars each. Tool
/// rows, trace rows (filtered in SQL), other roles, blank content and
/// internal wake prompts are skipped — the Stark analogue of upstream
/// indexing only user text and finished assistant *text parts* (tool
/// inputs/outputs live in `metadata_json` here and are never read).
fn extract_indexed_texts(messages: &[(String, String)]) -> Vec<String> {
    let mut texts = Vec::with_capacity(messages.len());
    for (role, content) in messages {
        let role = role.trim().to_ascii_lowercase();
        if !matches!(role.as_str(), "user" | "assistant" | "agent") {
            continue;
        }
        if content.trim().is_empty()
            || INTERNAL_PREFIXES
                .iter()
                .any(|prefix| content.starts_with(prefix))
        {
            continue;
        }
        texts.push(content.chars().take(MAX_TEXT_PER_MESSAGE).collect());
    }
    texts
}

/// Stable FNV-1a hash (deliberately not `DefaultHasher`, whose keys are
/// not stable across process runs) over the folded title and texts, so
/// change detection survives restarts. Change detector only, not a
/// security hash.
fn content_hash(title: &str, texts: &[String]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(title.as_bytes());
    mix(&[0xff]);
    for text in texts {
        mix(text.as_bytes());
        mix(&[0xff]);
    }
    format!("{hash:016x}")
}

fn fold_text(value: &str) -> String {
    FOLDS
        .iter()
        .fold(value.to_string(), |text, (from, to)| text.replace(from, to))
}

/// Splits a query into sanitized terms: folded first (so extra-letter
/// queries match folded index text), quotes stripped, tokens without an
/// alphanumeric character dropped, and bare `AND`/`OR`/`NOT` operators
/// dropped instead of being treated as search terms. Order-preserving
/// dedup keeps `MATCH` expressions short.
fn sanitize_terms(query: &str) -> Vec<String> {
    let folded = fold_text(query);
    let mut seen: HashSet<String> = HashSet::new();
    let mut terms = Vec::new();
    for raw in folded.split_whitespace() {
        let cleaned: String = raw.chars().filter(|ch| *ch != '"').collect();
        if cleaned.is_empty() || !cleaned.chars().any(|ch| ch.is_alphanumeric()) {
            continue;
        }
        if matches!(cleaned.to_ascii_lowercase().as_str(), "and" | "or" | "not") {
            continue;
        }
        if seen.insert(cleaned.clone()) {
            terms.push(cleaned);
        }
    }
    terms
}

fn contains_any_term(text: &str, terms: &[String]) -> bool {
    let lowered = text.to_lowercase();
    terms
        .iter()
        .any(|term| lowered.contains(&term.to_lowercase()))
}

fn count_occurrences(haystack_lower: &str, needle_lower: &str) -> usize {
    if needle_lower.is_empty() {
        return 0;
    }
    haystack_lower.matches(needle_lower).count()
}

fn strip_snippet_markers(snippet: &str) -> String {
    snippet.replace("<b>", "").replace("</b>", "")
}

/// Excerpt of `text` centered on the first matching term (longest terms
/// first, like upstream `makeSnippet`), with [`SNIPPET_CONTEXT`] chars of
/// context per side, whitespace collapsed, and `…` at cut edges. Falls
/// back to the leading excerpt when nothing matches.
fn make_snippet(text: &str, terms: &[String]) -> String {
    if text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let lowered = text.to_lowercase();
    let mut longest_first: Vec<&String> = terms.iter().collect();
    longest_first.sort_by_key(|term| std::cmp::Reverse(term.chars().count()));

    let mut origin: Option<usize> = None;
    for term in longest_first {
        if let Some(byte_index) = lowered.find(&term.to_lowercase()) {
            origin = Some(char_index_for_byte(text, byte_index));
            break;
        }
    }
    let (start, end) = match origin {
        Some(at) => (
            at.saturating_sub(SNIPPET_CONTEXT),
            (at + SNIPPET_CONTEXT).min(chars.len()),
        ),
        None => (0, chars.len().min(SNIPPET_CONTEXT * 2)),
    };
    let body: String = chars[start..end]
        .iter()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.push_str(&body);
    if end < chars.len() {
        snippet.push('…');
    }
    snippet
}

/// Char index for a byte offset into `lowered`, whose byte layout can
/// differ from `text` after lowercasing; clamps to a char boundary.
fn char_index_for_byte(text: &str, byte_index: usize) -> usize {
    let mut clamped = byte_index.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    text[..clamped].chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatStore;
    use std::path::Path;

    async fn open_store(dir: &tempfile::TempDir) -> ChatStore {
        ChatStore::open(dir.path()).await.unwrap()
    }

    async fn seed_chat(
        store: &ChatStore,
        dir: &Path,
        title: &str,
        messages: &[(&str, &str, bool)],
    ) -> String {
        let workspace = dir.to_string_lossy().to_string();
        let chat = store
            .create_chat("_general", &workspace, title, "model")
            .await
            .unwrap();
        let id = chat["id"].as_str().unwrap().to_string();
        for (role, text, is_trace) in messages {
            store
                .append_message(&id, role, text, *is_trace)
                .await
                .unwrap();
        }
        id
    }

    #[tokio::test]
    async fn fts5_virtual_table_is_creatable() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        // The verdict this module header records: FTS5 exists in the
        // bundled sqlx SQLite and is the mode ensure_schema selects.
        assert!(fts5_available(&store.pool).await.unwrap());
        assert_eq!(ensure_schema(&store.pool).await.unwrap(), SearchMode::Fts5);
        store.close().await;
    }

    #[tokio::test]
    async fn fts5_match_path_returns_hits_directly() {
        // Guard against the public search silently degrading to the
        // fallback scan: the raw MATCH/bm25/snippet query must work.
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Direct FTS path",
            &[("user", "directmatch body term", false)],
        )
        .await;
        assert!(store.index_session(&id).await.unwrap());

        let hits = search_fts5(&store.pool, &["directmatch".to_string()], 5)
            .await
            .expect("FTS5 MATCH query must succeed");
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, id);
        assert!(hits[0].snippet.contains("directmatch"));
        assert!(hits[0].rank.is_finite());

        // Title-column snippet (column index 1) carries a title-only hit.
        let hits = search_fts5(&store.pool, &["direct".to_string()], 5)
            .await
            .expect("FTS5 MATCH query must succeed");
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        store.close().await;
    }

    #[tokio::test]
    async fn index_unknown_session_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        assert!(!store.index_session("chat-missing").await.unwrap());
        assert!(
            store
                .search_sessions("anything", 10)
                .await
                .unwrap()
                .is_empty()
        );
        store.close().await;
    }

    #[tokio::test]
    async fn search_hits_are_ranked_with_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ";
        let dense_text = format!("{} {}", "quokka ".repeat(12), filler.repeat(8));
        let sparse_text = format!("{} quokka {}", filler.repeat(8), filler.repeat(8));
        let dense = seed_chat(
            &store,
            dir.path(),
            "Dense notes",
            &[
                ("user", dense_text.as_str(), false),
                ("assistant", "more quokka observations here", false),
            ],
        )
        .await;
        let sparse = seed_chat(
            &store,
            dir.path(),
            "Sparse notes",
            &[("user", sparse_text.as_str(), false)],
        )
        .await;
        seed_chat(
            &store,
            dir.path(),
            "Unrelated",
            &[("user", "cooking recipes and gardening", false)],
        )
        .await;

        store.rebuild_search_index().await.unwrap();
        let hits = store.search_sessions("quokka", 10).await.unwrap();
        assert_eq!(hits.len(), 2, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, dense);
        assert_eq!(hits[1].session_id, sparse);
        assert!(hits[0].rank <= hits[1].rank, "hits must be best-first");
        for hit in &hits {
            assert!(
                hit.snippet.to_lowercase().contains("quokka"),
                "snippet must excerpt the match: {:?}",
                hit.snippet
            );
            assert!(!hit.snippet.contains("<b>"), "markers must be stripped");
        }
        store.close().await;
    }

    #[tokio::test]
    async fn title_only_hit_returns_title_snippet() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Zebra migration plan",
            &[("user", "hello world, nothing relevant", false)],
        )
        .await;
        assert!(store.index_session(&id).await.unwrap());

        let hits = store.search_sessions("zebra", 5).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, id);
        assert_eq!(hits[0].title, "Zebra migration plan");
        assert!(
            hits[0].snippet.to_lowercase().contains("zebra"),
            "snippet: {:?}",
            hits[0].snippet
        );
        store.close().await;
    }

    #[tokio::test]
    async fn snippet_excerpts_long_body_around_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let filler = "filler words padding this long message body ";
        let body = format!(
            "{}{} needleterm {} tailend",
            filler.repeat(6),
            filler.repeat(6),
            filler.repeat(6)
        );
        let id = seed_chat(&store, dir.path(), "Long chat", &[("user", &body, false)]).await;
        assert!(store.index_session(&id).await.unwrap());

        let hits = store.search_sessions("needleterm", 5).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        let snippet = &hits[0].snippet;
        assert!(snippet.contains("needleterm"), "snippet: {snippet:?}");
        assert!(
            snippet.chars().count() < body.chars().count(),
            "snippet must be an excerpt, not the whole body"
        );
        store.close().await;
    }

    #[tokio::test]
    async fn remove_session_clears_hits() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Removable",
            &[("user", "findme unique term", false)],
        )
        .await;
        assert!(store.index_session(&id).await.unwrap());
        assert_eq!(store.search_sessions("findme", 5).await.unwrap().len(), 1);

        assert!(store.remove_session_search(&id).await.unwrap());
        assert!(store.search_sessions("findme", 5).await.unwrap().is_empty());
        assert!(!store.remove_session_search(&id).await.unwrap());
        store.close().await;
    }

    #[tokio::test]
    async fn incremental_reindex_after_append_without_full_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Incremental",
            &[("user", "alpha beta first version", false)],
        )
        .await;

        assert!(store.index_session(&id).await.unwrap());
        // Unchanged content is skipped via the state hash/count.
        assert!(!store.index_session(&id).await.unwrap());

        store
            .append_message(&id, "assistant", "gamma delta appended later", false)
            .await
            .unwrap();
        assert!(store.search_sessions("gamma", 5).await.unwrap().is_empty());

        // Per-session reindex only — no rebuild_search_index call.
        assert!(store.index_session(&id).await.unwrap());
        let hits = store.search_sessions("gamma", 5).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, id);
        assert!(!store.index_session(&id).await.unwrap());
        store.close().await;
    }

    #[tokio::test]
    async fn empty_query_returns_no_hits() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Something searchable",
            &[("user", "alpha beta", false)],
        )
        .await;
        assert!(store.index_session(&id).await.unwrap());

        assert!(store.search_sessions("", 5).await.unwrap().is_empty());
        assert!(store.search_sessions("   ", 5).await.unwrap().is_empty());
        assert!(
            store
                .search_sessions("!!! ???", 5)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.search_sessions("alpha", 0).await.unwrap().is_empty());
        store.close().await;
    }

    #[tokio::test]
    async fn queries_are_and_sanitized() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let only_alpha = seed_chat(
            &store,
            dir.path(),
            "Only alpha",
            &[("user", "alpha appears alone here", false)],
        )
        .await;
        let both = seed_chat(
            &store,
            dir.path(),
            "Both terms",
            &[("user", "alpha and beta together", false)],
        )
        .await;
        store.rebuild_search_index().await.unwrap();
        let _ = only_alpha;

        // AND semantics: every quoted term must be present.
        let hits = store.search_sessions("alpha beta", 10).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, both);

        // Bare FTS operators are dropped, not executed.
        let hits = store.search_sessions("alpha AND beta", 10).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, both);

        // Unterminated quote / injection-shaped input is inert text.
        let hits = store.search_sessions("\"alpha beta", 10).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        let hits = store
            .search_sessions("alpha\" OR beta\"; DROP TABLE chats; --", 10)
            .await
            .unwrap();
        assert!(hits.is_empty(), "hits: {hits:?}");
        // The chats table survived and plain search still works.
        assert_eq!(store.search_sessions("alpha", 10).await.unwrap().len(), 2);
        store.close().await;
    }

    #[tokio::test]
    async fn rename_session_replaces_title_hit() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Original heading",
            &[("user", "neutral body text", false)],
        )
        .await;
        assert!(store.index_session(&id).await.unwrap());
        assert_eq!(store.search_sessions("original", 5).await.unwrap().len(), 1);

        assert!(
            store
                .rename_session_search(&id, "Renamed headingxyz")
                .await
                .unwrap()
        );
        assert!(
            store
                .search_sessions("original", 5)
                .await
                .unwrap()
                .is_empty()
        );
        let hits = store.search_sessions("headingxyz", 5).await.unwrap();
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].session_id, id);
        store.close().await;
    }

    #[tokio::test]
    async fn rebuild_skips_tool_trace_and_internal_rows_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir).await;
        let id = seed_chat(
            &store,
            dir.path(),
            "Mixed rows",
            &[
                ("user", "visiblebodyterm", false),
                ("tool", "toolonlyterm should not index", false),
                ("user", "traceonlyterm should not index", true),
                ("user", "[AGENT RESULT] internalonlyterm", false),
                ("system", "systemonlyterm should not index", false),
            ],
        )
        .await;
        let other = seed_chat(
            &store,
            dir.path(),
            "Other chat",
            &[("agent", "visiblebodyterm too", false)],
        )
        .await;

        let rewritten = store.rebuild_search_index().await.unwrap();
        assert_eq!(rewritten, 2);
        for term in [
            "toolonlyterm",
            "traceonlyterm",
            "internalonlyterm",
            "systemonlyterm",
        ] {
            assert!(
                store.search_sessions(term, 5).await.unwrap().is_empty(),
                "{term} must not be indexed"
            );
        }
        let hits = store.search_sessions("visiblebodyterm", 10).await.unwrap();
        assert_eq!(hits.len(), 2, "hits: {hits:?}");
        assert!(hits.iter().any(|hit| hit.session_id == id));
        assert!(hits.iter().any(|hit| hit.session_id == other));

        // Idempotent: a second full rebuild rewrites nothing.
        assert_eq!(store.rebuild_search_index().await.unwrap(), 0);
        assert_eq!(
            store
                .search_sessions("visiblebodyterm", 10)
                .await
                .unwrap()
                .len(),
            2
        );
        store.close().await;
    }
}
