//! Local SQLite FTS5 indexing, body sanitization, and safe query escaping.

use mail_render::plain::strip_html_to_plain;
use rusqlite::{Connection as SyncConnection, params};

/// Maximum UTF-8 byte length indexed per message body in `messages_fts` (`256 KB`).
pub const MAX_FTS_BODY_BYTES: usize = 262_144;

/// Converts raw user search input into an escaped FTS5 `MATCH` expression.
///
/// Splits on Unicode whitespace, escapes embedded `"` as `""`, wraps each token in `"..."`,
/// and joins tokens with spaces so special FTS5 operators or punctuation (`@`, `-`, `"`, `*`,
/// `^`, `:`, `(`, `)`, `NOT`, `OR`, `NEAR`) never trigger SQLite syntax errors.
pub fn build_fts_match_query(raw: &str) -> Option<String> {
    let mut quoted = Vec::new();
    for token in raw.split_whitespace() {
        let escaped = token.replace('"', "\"\"");
        quoted.push(format!("\"{escaped}\""));
    }
    if quoted.is_empty() {
        None
    } else {
        Some(quoted.join(" "))
    }
}

/// Builds bounded UTF-8 plain text (`<= MAX_FTS_BODY_BYTES`) for FTS5 body indexing.
///
/// Prefers `raw_plain` when non-empty; otherwise strips HTML from `raw_html`.
/// Returns an empty string when neither body part contains text (`HeadersOnly`).
pub fn sanitize_fts_body(raw_plain: Option<&str>, raw_html: Option<&str>) -> String {
    if let Some(plain) = raw_plain.filter(|s| !s.trim().is_empty()) {
        truncate_utf8_bytes(plain, MAX_FTS_BODY_BYTES).to_owned()
    } else if let Some(html) = raw_html.filter(|s| !s.trim().is_empty()) {
        let stripped = strip_html_to_plain(html);
        truncate_utf8_bytes(&stripped, MAX_FTS_BODY_BYTES).to_owned()
    } else {
        String::new()
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn format_fts_sender(from_name: &str, from_address: &str) -> String {
    let name = from_name.trim();
    let addr = from_address.trim();
    match (name.is_empty(), addr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => name.to_owned(),
        (true, false) => addr.to_owned(),
        (false, false) => format!("{name} {addr}"),
    }
}

/// Replaces any existing `messages_fts` row for `message_id` and inserts the updated entry.
pub(crate) fn upsert_message_fts_sync(
    conn: &SyncConnection,
    message_id: &str,
    from_name: &str,
    from_address: &str,
    subject: &str,
    body_plain: &str,
) -> rusqlite::Result<()> {
    let sender = format_fts_sender(from_name, from_address);
    let bounded_body = truncate_utf8_bytes(body_plain, MAX_FTS_BODY_BYTES);
    conn.execute(
        "DELETE FROM messages_fts WHERE message_id = ?1",
        params![message_id],
    )?;
    conn.execute(
        "INSERT INTO messages_fts (message_id, sender, subject, body_plain) \
         VALUES (?1, ?2, ?3, ?4)",
        params![message_id, sender, subject, bounded_body],
    )?;
    Ok(())
}

struct BackfillRow {
    rowid: i64,
    message_id: String,
    from_name: String,
    from_address: String,
    subject: String,
    body_state: String,
    raw_plain: Option<String>,
    raw_html: Option<String>,
}

const BACKFILL_BATCH_SIZE: i64 = 256;

/// Backfills `messages_fts` for all existing rows during the `v3 -> v4` migration transaction.
pub(crate) fn backfill_messages_fts_sync(conn: &SyncConnection) -> rusqlite::Result<()> {
    let mut last_rowid: i64 = 0;

    loop {
        let rows: Vec<BackfillRow> = {
            let mut stmt = conn.prepare_cached(
                "SELECT m.rowid, m.message_id, m.from_name, m.from_address, m.subject, \
                        m.body_state, b.raw_plain, b.raw_html \
                 FROM messages m \
                 LEFT JOIN message_bodies b ON b.message_id = m.message_id \
                 WHERE m.rowid > ?1 \
                 ORDER BY m.rowid ASC \
                 LIMIT ?2",
            )?;
            stmt.query_map(params![last_rowid, BACKFILL_BATCH_SIZE], |row| {
                Ok(BackfillRow {
                    rowid: row.get(0)?,
                    message_id: row.get(1)?,
                    from_name: row.get(2)?,
                    from_address: row.get(3)?,
                    subject: row.get(4)?,
                    body_state: row.get(5)?,
                    raw_plain: row.get(6)?,
                    raw_html: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        if rows.is_empty() {
            break;
        }

        for row in rows {
            last_rowid = row.rowid;
            let body_plain = if row.body_state == "Cached" {
                sanitize_fts_body(row.raw_plain.as_deref(), row.raw_html.as_deref())
            } else {
                String::new()
            };
            upsert_message_fts_sync(
                conn,
                &row.message_id,
                &row.from_name,
                &row.from_address,
                &row.subject,
                &body_plain,
            )?;
        }
    }

    Ok(())
}
