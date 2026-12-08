//! JWZ-lite candidate thread matching, thread aggregate recomputation, and JSON/LIKE helpers.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection as SyncConnection;

use crate::domain::{AccountId, ThreadId};
use crate::sync::ingest::ParsedMessage;

/// Normalizes a non-empty `rfc_message_id` / `in_reply_to` token for case-insensitive dedup.
pub(super) fn normalize_rfc_id_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
}

/// Per-batch mapping from normalized lowercase keys to exact stored `rfc_message_id` /
/// `in_reply_to` spellings, loaded once from the covering partial indexes
/// `idx_messages_account_rfc_id` / `idx_messages_account_in_reply_to` so every subsequent lookup
/// stays an O(log N) exact `=` index seek.
pub(super) struct RfcIdAliasMap {
    needed: HashSet<String>,
    aliases: HashMap<String, Vec<String>>,
}

impl RfcIdAliasMap {
    pub(super) fn load_rfc_message_ids(
        conn: &SyncConnection,
        account_id: &AccountId,
        needed: HashSet<String>,
    ) -> rusqlite::Result<Self> {
        Self::load_column(
            conn,
            account_id,
            needed,
            "SELECT DISTINCT rfc_message_id FROM messages \
             WHERE account_id = ?1 AND rfc_message_id IS NOT NULL",
        )
    }

    pub(super) fn load_in_reply_to(
        conn: &SyncConnection,
        account_id: &AccountId,
        needed: HashSet<String>,
    ) -> rusqlite::Result<Self> {
        Self::load_column(
            conn,
            account_id,
            needed,
            "SELECT DISTINCT in_reply_to FROM messages \
             WHERE account_id = ?1 AND in_reply_to IS NOT NULL",
        )
    }

    fn load_column(
        conn: &SyncConnection,
        account_id: &AccountId,
        needed: HashSet<String>,
        sql: &str,
    ) -> rusqlite::Result<Self> {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        if !needed.is_empty() {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(rusqlite::params![account_id.as_str()])?;
            let mut norm_buf = String::new();
            while let Some(row) = rows.next()? {
                let raw = row.get_ref(0)?.as_str()?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                norm_buf.clear();
                norm_buf.push_str(trimmed);
                norm_buf.make_ascii_lowercase();
                if needed.contains(norm_buf.as_str()) {
                    let entry = match aliases.get_mut(norm_buf.as_str()) {
                        Some(entry) => entry,
                        None => aliases.entry(norm_buf.clone()).or_default(),
                    };
                    if !entry.iter().any(|existing| existing == raw) {
                        entry.push(raw.to_owned());
                    }
                }
            }
        }
        Ok(Self { needed, aliases })
    }

    pub(super) fn aliases_for(&self, id: &str) -> &[String] {
        normalize_rfc_id_key(id)
            .and_then(|norm| self.aliases.get(&norm))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        !self.aliases_for(id).is_empty()
    }

    pub(super) fn record(&mut self, raw: &str) {
        if let Some(norm) = normalize_rfc_id_key(raw)
            && self.needed.contains(&norm)
        {
            let entry = self.aliases.entry(norm).or_default();
            if !entry.iter().any(|existing| existing == raw) {
                entry.push(raw.to_owned());
            }
        }
    }
}

pub(super) fn find_jwz_candidate_threads_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    msg: &ParsedMessage,
    rfc_aliases: &RfcIdAliasMap,
    irt_aliases: &RfcIdAliasMap,
) -> rusqlite::Result<Vec<ThreadId>> {
    let mut candidate_set: HashSet<ThreadId> = HashSet::new();

    // 1. Collect all referenced IDs (in_reply_to + references), deduplicated case-insensitively.
    let mut ref_ids: Vec<&str> = Vec::new();
    let mut seen_ref_keys: HashSet<String> = HashSet::new();
    if let Some(irt) = msg.in_reply_to.as_deref()
        && let Some(key) = normalize_rfc_id_key(irt)
        && seen_ref_keys.insert(key)
    {
        ref_ids.push(irt);
    }
    for r in &msg.references {
        if let Some(key) = normalize_rfc_id_key(r)
            && seen_ref_keys.insert(key)
        {
            ref_ids.push(r.as_str());
        }
    }

    // 1a. Existing messages whose rfc_message_id is referenced by this incoming message.
    if !ref_ids.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND rfc_message_id = ?2",
        )?;
        for ref_id in &ref_ids {
            for alias in rfc_aliases.aliases_for(ref_id) {
                let mut rows = stmt.query(rusqlite::params![account_id.as_str(), alias])?;
                while let Some(row) = rows.next()? {
                    let raw: String = row.get(0)?;
                    if let Ok(tid) = ThreadId::parse(&raw) {
                        candidate_set.insert(tid);
                    }
                }
            }
        }
    }

    // 2. Duplicate root across mapped folders (same `rfc_message_id`, e.g. INBOX + All Mail) and
    //    late-arriving parent (existing messages referencing `self_rfc_id` via `in_reply_to` or `references_json`).
    if let Some(self_rfc_id) = msg.rfc_message_id.as_deref() {
        let self_rfc_matches = rfc_aliases.aliases_for(self_rfc_id);
        if !self_rfc_matches.is_empty() {
            let mut self_stmt = conn.prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE account_id = ?1 AND rfc_message_id = ?2",
            )?;
            for alias in self_rfc_matches {
                let mut rows = self_stmt.query(rusqlite::params![account_id.as_str(), alias])?;
                while let Some(row) = rows.next()? {
                    let raw: String = row.get(0)?;
                    if let Ok(tid) = ThreadId::parse(&raw) {
                        candidate_set.insert(tid);
                    }
                }
            }
        }

        let self_irt_matches = irt_aliases.aliases_for(self_rfc_id);
        if !self_irt_matches.is_empty() {
            let mut irt_stmt = conn.prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE account_id = ?1 AND in_reply_to = ?2",
            )?;
            for alias in self_irt_matches {
                let mut rows = irt_stmt.query(rusqlite::params![account_id.as_str(), alias])?;
                while let Some(row) = rows.next()? {
                    let raw: String = row.get(0)?;
                    if let Ok(tid) = ThreadId::parse(&raw) {
                        candidate_set.insert(tid);
                    }
                }
            }
        }

        // Exact token check on references_json (escaped JSON string `"<id>"`) using LIKE prefilter.
        let trimmed_self = self_rfc_id.trim();
        if !trimmed_self.is_empty() {
            let quoted_token = encode_json_string(trimmed_self);
            let like_pattern = format!("%{}%", escape_like(&quoted_token));
            let mut ref_stmt = conn.prepare(
                "SELECT DISTINCT thread_id, references_json FROM messages \
                 WHERE account_id = ?1 AND references_json LIKE ?2 ESCAPE '\\'",
            )?;
            let mut rows = ref_stmt.query(rusqlite::params![account_id.as_str(), like_pattern])?;
            while let Some(row) = rows.next()? {
                let raw_tid: String = row.get(0)?;
                let refs_json: String = row.get(1)?;
                if json_list_contains(&refs_json, trimmed_self)
                    && let Ok(tid) = ThreadId::parse(&raw_tid)
                {
                    candidate_set.insert(tid);
                }
            }
        }
    }

    Ok(candidate_set.into_iter().collect())
}

const DEDUP_COUNT_SQL: &str = "COUNT(DISTINCT CASE \
    WHEN rfc_message_id IS NOT NULL AND TRIM(rfc_message_id) != '' \
        THEN 'r:' || LOWER(TRIM(rfc_message_id)) \
    ELSE 'm:' || message_id \
END)";

const LATEST_TIEBREAK_SQL: &str = "ORDER BY received_at_ms DESC, \
    CASE WHEN body_state = 'Cached' THEN 0 ELSE 1 END ASC, \
    CASE WHEN standard_folder != 'archive' THEN 0 ELSE 1 END ASC, \
    message_id DESC LIMIT 1";

pub(crate) fn recompute_thread_aggregates_sync(
    conn: &SyncConnection,
    thread_id: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    // Non-disposal messages drive aggregates when present; disposal-only threads use all messages.
    let non_disposal_count: i64 = conn.query_row(
        &format!(
            "SELECT {DEDUP_COUNT_SQL} FROM messages \
             WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk')"
        ),
        rusqlite::params![thread_id],
        |row| row.get(0),
    )?;

    let (latest_at, latest_at_ms, subject, snippet, is_unread, is_starred, msg_count): (
        String,
        i64,
        String,
        String,
        i64,
        i64,
        i64,
    ) = if non_disposal_count > 0 {
        let (latest_at, latest_at_ms, subject, snippet): (String, i64, String, String) = conn
            .query_row(
                &format!(
                    "SELECT received_at, received_at_ms, subject, snippet \
                     FROM messages \
                     WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk') \
                     {LATEST_TIEBREAK_SQL}"
                ),
                rusqlite::params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let (is_unread, is_starred): (i64, i64) = conn.query_row(
            "SELECT COALESCE(MAX(is_unread), 0), COALESCE(MAX(is_starred), 0) \
             FROM messages \
             WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk')",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        (
            latest_at,
            latest_at_ms,
            subject,
            snippet,
            is_unread,
            is_starred,
            non_disposal_count,
        )
    } else {
        let total_count: i64 = conn.query_row(
            &format!("SELECT {DEDUP_COUNT_SQL} FROM messages WHERE thread_id = ?1"),
            rusqlite::params![thread_id],
            |row| row.get(0),
        )?;
        if total_count == 0 {
            conn.execute(
                "DELETE FROM threads WHERE thread_id = ?1",
                rusqlite::params![thread_id],
            )?;
            return Ok(());
        }
        let (latest_at, latest_at_ms, subject, snippet): (String, i64, String, String) = conn
            .query_row(
                &format!(
                    "SELECT received_at, received_at_ms, subject, snippet \
                     FROM messages WHERE thread_id = ?1 \
                     {LATEST_TIEBREAK_SQL}"
                ),
                rusqlite::params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let (is_unread, is_starred): (i64, i64) = conn.query_row(
            "SELECT COALESCE(MAX(is_unread), 0), COALESCE(MAX(is_starred), 0) \
             FROM messages WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        (
            latest_at,
            latest_at_ms,
            subject,
            snippet,
            is_unread,
            is_starred,
            total_count,
        )
    };

    conn.execute(
        "UPDATE threads \
         SET subject = ?1, snippet = ?2, latest_message_at = ?3, latest_message_at_ms = ?4, \
             is_unread = ?5, is_starred = ?6, message_count = ?7, updated_at_ms = ?8 \
         WHERE thread_id = ?9",
        rusqlite::params![
            subject,
            snippet,
            latest_at,
            latest_at_ms,
            is_unread,
            is_starred,
            msg_count,
            now_ms,
            thread_id,
        ],
    )?;
    Ok(())
}

fn encode_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(super) fn encode_json_string_list(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&encode_json_string(item));
    }
    out.push(']');
    out
}

pub(crate) fn decode_json_string_list(json_array: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = json_array.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() || c == '[' {
            chars.next();
        } else {
            break;
        }
    }
    while let Some(c) = chars.next() {
        if c == ']' {
            break;
        }
        if c != '"' {
            continue;
        }
        let mut elem = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('"') => elem.push('"'),
                    Some('\\') => elem.push('\\'),
                    Some('/') => elem.push('/'),
                    Some('n') => elem.push('\n'),
                    Some('r') => elem.push('\r'),
                    Some('t') => elem.push('\t'),
                    Some('b') => elem.push('\u{0008}'),
                    Some('f') => elem.push('\u{000C}'),
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(decoded) = char::from_u32(code)
                        {
                            elem.push(decoded);
                        }
                    }
                    Some(other) => elem.push(other),
                    None => break,
                },
                other => elem.push(other),
            }
        }
        out.push(elem);
    }
    out
}

fn json_list_contains(json_array: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return false;
    }
    decode_json_string_list(json_array)
        .iter()
        .any(|elem| elem.trim().eq_ignore_ascii_case(needle))
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
