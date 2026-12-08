//! Read-only thread detail loading (`ReadPool`) and atomic on-demand body persistence.

use std::collections::HashMap;

use jiff::Timestamp;
use mail_render::plain::strip_html_to_plain;
use rusqlite::{Connection as SyncConnection, OptionalExtension, params};

use super::mailbox::visibility_predicate;
use super::with_read_txn;
use crate::domain::{
    AccountId, AttachmentBlobState, AttachmentId, AttachmentSummary, FetchedBodyDetail,
    MessageBodyState, MessageId, StandardFolder, ThreadDetail, ThreadId, ThreadMessageDetail,
};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::sync::{
    decode_json_string_list, recompute_thread_aggregates_sync,
    upgrade_message_headers_only_to_cached_sync,
};
use crate::sync::ingest::{BodyState, ParsedMessage};

/// Inline cached attachment coordinate used to load local `cid:` image bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InlineCidAttachment {
    pub content_id: String,
    pub blob_uuid: String,
}

/// Loads cached inline `cid:` attachment coordinates for one message strictly on `ReadPool`.
pub(crate) fn load_inline_cid_attachments_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &MessageId,
) -> rusqlite::Result<Vec<InlineCidAttachment>> {
    with_read_txn(conn, |conn| {
        let mut stmt = conn.prepare(
            "SELECT content_id, blob_uuid \
             FROM attachments \
             WHERE account_id = ?1 \
               AND message_id = ?2 \
               AND is_inline = 1 \
               AND blob_state = 'Cached' \
               AND content_id IS NOT NULL \
               AND blob_uuid IS NOT NULL \
             ORDER BY attachment_id ASC",
        )?;
        stmt.query_map(params![account_id.as_str(), message_id.as_str()], |row| {
            Ok(InlineCidAttachment {
                content_id: row.get(0)?,
                blob_uuid: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}

/// Metadata needed to perform an on-demand IMAP `UID FETCH` for a single message.
#[derive(Debug, Clone)]
pub(crate) struct MessageFetchTarget {
    pub message_id: MessageId,
    pub standard_folder: StandardFolder,
    pub remote_folder_name: Option<String>,
    pub uidvalidity: Option<u32>,
    pub uid: Option<u32>,
    pub is_unread: bool,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub snippet: String,
    pub body_state: MessageBodyState,
    pub raw_plain: Option<String>,
    pub raw_html: Option<String>,
}

/// Computes the displayable plain-text body (raw plain text, or sanitized HTML-to-plain fallback).
pub(crate) fn resolve_display_body_plain(
    raw_plain: Option<&str>,
    raw_html: Option<&str>,
) -> String {
    if let Some(plain) = raw_plain.filter(|s| !s.trim().is_empty()) {
        return plain.to_owned();
    }
    if let Some(html) = raw_html.filter(|s| !s.trim().is_empty()) {
        return strip_html_to_plain(html);
    }
    raw_plain.unwrap_or_default().to_owned()
}

/// Loads one thread's chronological messages strictly inside a WAL read-only transaction.
///
/// Non-disposal views (`Inbox`, `Sent`, `Archive`) include received and inline `Sent` messages
/// while excluding `Trash` and `Junk`. Disposal views (`Trash`, `Junk`) include only messages
/// in that folder.
pub(crate) fn load_thread_detail_sync(
    conn: &SyncConnection,
    thread_id: &ThreadId,
    folder: StandardFolder,
) -> rusqlite::Result<Option<ThreadDetail>> {
    with_read_txn(conn, |conn| {
        let Some((aid_raw, account_display_name, thread_subject)) = conn
            .query_row(
                "SELECT t.account_id, a.display_name, t.subject \
                 FROM threads t \
                 JOIN accounts a ON a.account_id = t.account_id \
                 WHERE t.thread_id = ?1",
                params![thread_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };

        let account_id = AccountId::parse(&aid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let vis_m = visibility_predicate(folder, "m");
        let sql = format!(
            "SELECT \
                 m.message_id, \
                 m.account_id, \
                 m.standard_folder, \
                 m.from_name, \
                 m.from_address, \
                 m.to_json, \
                 m.cc_json, \
                 m.subject, \
                 m.snippet, \
                 m.received_at, \
                 m.received_at_ms, \
                 m.is_unread, \
                 m.is_starred, \
                 m.has_attachments, \
                 m.body_state, \
                 mb.raw_plain, \
                 mb.raw_html, \
                 m.rfc_message_id, \
                 m.uid \
             FROM messages m \
             LEFT JOIN message_bodies mb ON mb.message_id = m.message_id \
             WHERE m.thread_id = ?1 AND {vis_m} \
             ORDER BY m.received_at_ms ASC, m.message_id ASC"
        );

        let mut stmt = conn.prepare(&sql)?;
        let candidates = stmt
            .query_map(params![thread_id.as_str()], decode_thread_message_candidate)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut messages = dedup_thread_messages(candidates, folder);

        if !messages.is_empty() {
            let mut att_stmt = conn.prepare(
                "SELECT attachment_id, filename, mime_type, size_bytes, blob_state \
                 FROM attachments \
                 WHERE account_id = ?1 AND message_id = ?2 AND is_inline = 0 \
                 ORDER BY attachment_id ASC",
            )?;
            for msg in &mut messages {
                msg.attachments = att_stmt
                    .query_map(
                        params![msg.account_id.as_str(), msg.message_id.as_str()],
                        decode_attachment_summary,
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
        }

        let is_unread = messages.iter().any(|m| m.is_unread);
        let is_starred = messages.iter().any(|m| m.is_starred);
        let subject = if thread_subject.trim().is_empty() {
            messages
                .iter()
                .find(|m| !m.subject.trim().is_empty())
                .map(|m| m.subject.clone())
                .unwrap_or_default()
        } else {
            thread_subject
        };

        Ok(Some(ThreadDetail {
            thread_id: thread_id.clone(),
            account_id,
            account_display_name,
            subject,
            is_unread,
            is_starred,
            messages,
        }))
    })
}

struct ThreadMessageCandidate {
    detail: ThreadMessageDetail,
    rfc_message_id: Option<String>,
    uid: Option<u32>,
}

fn decode_thread_message_candidate(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ThreadMessageCandidate> {
    let mid_raw: String = row.get(0)?;
    let aid_raw: String = row.get(1)?;
    let folder_raw: String = row.get(2)?;
    let to_json: String = row.get(5)?;
    let cc_json: String = row.get(6)?;
    let body_state_raw: String = row.get(14)?;
    let raw_plain: Option<String> = row.get(15)?;
    let raw_html: Option<String> = row.get(16)?;
    let rfc_message_id: Option<String> = row.get(17)?;
    let uid_raw: Option<i64> = row.get(18)?;

    let body_state = MessageBodyState::from_db_str(&body_state_raw)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let body_plain = if body_state == MessageBodyState::Cached {
        resolve_display_body_plain(raw_plain.as_deref(), raw_html.as_deref())
    } else {
        String::new()
    };

    Ok(ThreadMessageCandidate {
        detail: ThreadMessageDetail {
            message_id: MessageId::parse(&mid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
            account_id: AccountId::parse(&aid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
            standard_folder: StandardFolder::from_db_str(&folder_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            from_name: row.get(3)?,
            from_address: row.get(4)?,
            to_addresses: decode_json_string_list(&to_json),
            cc_addresses: decode_json_string_list(&cc_json),
            subject: row.get(7)?,
            snippet: row.get(8)?,
            received_at: row.get(9)?,
            received_at_ms: row.get(10)?,
            is_unread: row.get::<_, i64>(11)? != 0,
            is_starred: row.get::<_, i64>(12)? != 0,
            has_attachments: row.get::<_, i64>(13)? != 0,
            body_state,
            body_plain,
            raw_plain,
            raw_html,
            attachments: Vec::new(),
        },
        rfc_message_id,
        uid: uid_raw.and_then(|v| u32::try_from(v).ok()),
    })
}

fn dedup_thread_messages(
    candidates: Vec<ThreadMessageCandidate>,
    active_folder: StandardFolder,
) -> Vec<ThreadMessageDetail> {
    let mut grouped: Vec<Vec<ThreadMessageCandidate>> = Vec::new();
    let mut key_to_group: HashMap<String, usize> = HashMap::new();
    let mut winners: Vec<ThreadMessageDetail> = Vec::with_capacity(candidates.len());

    for candidate in candidates {
        let key = candidate
            .rfc_message_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_ascii_lowercase);
        if let Some(key) = key {
            if let Some(&idx) = key_to_group.get(&key) {
                grouped[idx].push(candidate);
            } else {
                let idx = grouped.len();
                key_to_group.insert(key, idx);
                grouped.push(vec![candidate]);
            }
        } else {
            winners.push(candidate.detail);
        }
    }

    for mut group in grouped {
        let has_sent = group
            .iter()
            .any(|c| c.detail.standard_folder == StandardFolder::Sent);
        let merged_unread = group.iter().any(|c| c.detail.is_unread);
        let merged_starred = group.iter().any(|c| c.detail.is_starred);
        let best_idx = group
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                candidate_rank(a, active_folder, has_sent).cmp(&candidate_rank(
                    b,
                    active_folder,
                    has_sent,
                ))
            })
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        let mut winner = group.swap_remove(best_idx).detail;
        winner.is_unread = merged_unread;
        winner.is_starred = merged_starred;
        winners.push(winner);
    }

    winners.sort_by(|a, b| {
        a.received_at_ms
            .cmp(&b.received_at_ms)
            .then_with(|| a.message_id.as_str().cmp(b.message_id.as_str()))
    });
    winners
}

fn candidate_rank(
    candidate: &ThreadMessageCandidate,
    active_folder: StandardFolder,
    has_sent: bool,
) -> (u8, bool, u8, bool, &str) {
    let primary_tier = if has_sent {
        match (active_folder, candidate.detail.standard_folder) {
            (StandardFolder::Inbox, StandardFolder::Inbox) => 0,
            (StandardFolder::Inbox, StandardFolder::Sent) => 1,
            (_, StandardFolder::Sent) => 0,
            (_, StandardFolder::Inbox) => 1,
            (_, StandardFolder::Archive) => 2,
            (_, StandardFolder::Drafts) => 3,
            (_, StandardFolder::Trash) => 4,
            (_, StandardFolder::Junk) => 5,
        }
    } else {
        match candidate.detail.standard_folder {
            StandardFolder::Inbox | StandardFolder::Archive => 0,
            StandardFolder::Drafts => 1,
            StandardFolder::Trash => 2,
            StandardFolder::Junk => 3,
            StandardFolder::Sent => 0,
        }
    };
    let is_headers_only = candidate.detail.body_state != MessageBodyState::Cached;
    let folder_tiebreak = match candidate.detail.standard_folder {
        StandardFolder::Inbox => 0,
        StandardFolder::Sent => 1,
        StandardFolder::Archive => 2,
        StandardFolder::Drafts => 3,
        StandardFolder::Trash => 4,
        StandardFolder::Junk => 5,
    };
    (
        primary_tier,
        is_headers_only,
        folder_tiebreak,
        candidate.uid.is_none(),
        candidate.detail.message_id.as_str(),
    )
}

fn decode_attachment_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<AttachmentSummary> {
    let att_id_raw: String = row.get(0)?;
    let size_raw: i64 = row.get(3)?;
    let blob_state_raw: String = row.get(4)?;
    Ok(AttachmentSummary {
        attachment_id: AttachmentId::parse(&att_id_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        filename: row.get(1)?,
        mime_type: row.get(2)?,
        size_bytes: u64::try_from(size_raw).unwrap_or(0),
        blob_state: AttachmentBlobState::from_db_str(&blob_state_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}

/// Loads non-inline attachment summaries (`is_inline = 0`) for one message on `ReadPool`.
pub(crate) fn load_non_inline_attachments_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &MessageId,
) -> rusqlite::Result<Vec<AttachmentSummary>> {
    with_read_txn(conn, |conn| {
        let mut stmt = conn.prepare(
            "SELECT attachment_id, filename, mime_type, size_bytes, blob_state \
             FROM attachments \
             WHERE account_id = ?1 AND message_id = ?2 AND is_inline = 0 \
             ORDER BY attachment_id ASC",
        )?;
        stmt.query_map(
            params![account_id.as_str(), message_id.as_str()],
            decode_attachment_summary,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}

/// Metadata needed to read a cached attachment blob or fetch a `RemoteOnly` attachment via IMAP.
#[derive(Debug, Clone)]
pub(crate) struct AttachmentFetchTarget {
    pub attachment_id: AttachmentId,
    pub account_id: AccountId,
    pub message_id: MessageId,
    pub filename: String,
    pub mime_type: String,
    pub blob_uuid: Option<String>,
    pub blob_state: AttachmentBlobState,
    pub imap_section: String,
    pub remote_folder_name: Option<String>,
    pub uidvalidity: Option<u32>,
    pub uid: Option<u32>,
}

/// Loads coordinates and cache state for one non-inline attachment strictly on `ReadPool`.
pub(crate) fn load_attachment_fetch_target_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &MessageId,
    attachment_id: &AttachmentId,
) -> rusqlite::Result<Option<AttachmentFetchTarget>> {
    with_read_txn(conn, |conn| {
        conn.query_row(
            "SELECT \
                 a.attachment_id, \
                 a.account_id, \
                 a.message_id, \
                 a.filename, \
                 a.mime_type, \
                 a.blob_uuid, \
                 a.blob_state, \
                 a.imap_section, \
                 m.remote_folder_name, \
                 m.uidvalidity, \
                 m.uid \
             FROM attachments a \
             JOIN messages m \
               ON m.message_id = a.message_id AND m.account_id = a.account_id \
             WHERE a.account_id = ?1 \
               AND a.message_id = ?2 \
               AND a.attachment_id = ?3 \
               AND a.is_inline = 0",
            params![
                account_id.as_str(),
                message_id.as_str(),
                attachment_id.as_str()
            ],
            |row| {
                let att_raw: String = row.get(0)?;
                let aid_raw: String = row.get(1)?;
                let mid_raw: String = row.get(2)?;
                let blob_state_raw: String = row.get(6)?;
                let imap_section: Option<String> = row.get(7)?;
                let uidvalidity_raw: Option<i64> = row.get(9)?;
                let uid_raw: Option<i64> = row.get(10)?;
                Ok(AttachmentFetchTarget {
                    attachment_id: AttachmentId::parse(&att_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    account_id: AccountId::parse(&aid_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    message_id: MessageId::parse(&mid_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    filename: row.get(3)?,
                    mime_type: row.get(4)?,
                    blob_uuid: row.get(5)?,
                    blob_state: AttachmentBlobState::from_db_str(&blob_state_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    imap_section: imap_section.unwrap_or_default(),
                    remote_folder_name: row.get(8)?,
                    uidvalidity: uidvalidity_raw.and_then(|v| u32::try_from(v).ok()),
                    uid: uid_raw.and_then(|v| u32::try_from(v).ok()),
                })
            },
        )
        .optional()
    })
}

/// Loads every non-inline attachment fetch target for one message in stable attachment_id order.
pub(crate) fn load_attachment_fetch_targets_for_message_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &MessageId,
) -> rusqlite::Result<Vec<AttachmentFetchTarget>> {
    with_read_txn(conn, |conn| {
        let mut stmt = conn.prepare(
            "SELECT \
                 a.attachment_id, \
                 a.account_id, \
                 a.message_id, \
                 a.filename, \
                 a.mime_type, \
                 a.blob_uuid, \
                 a.blob_state, \
                 a.imap_section, \
                 m.remote_folder_name, \
                 m.uidvalidity, \
                 m.uid \
             FROM attachments a \
             JOIN messages m \
               ON m.message_id = a.message_id AND m.account_id = a.account_id \
             WHERE a.account_id = ?1 \
               AND a.message_id = ?2 \
               AND a.is_inline = 0 \
             ORDER BY a.attachment_id ASC",
        )?;
        stmt.query_map(
            params![account_id.as_str(), message_id.as_str()],
            decode_attachment_fetch_target,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}

fn decode_attachment_fetch_target(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<AttachmentFetchTarget> {
    let att_raw: String = row.get(0)?;
    let aid_raw: String = row.get(1)?;
    let mid_raw: String = row.get(2)?;
    let blob_state_raw: String = row.get(6)?;
    let imap_section: Option<String> = row.get(7)?;
    let uidvalidity_raw: Option<i64> = row.get(9)?;
    let uid_raw: Option<i64> = row.get(10)?;
    Ok(AttachmentFetchTarget {
        attachment_id: AttachmentId::parse(&att_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        account_id: AccountId::parse(&aid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        message_id: MessageId::parse(&mid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        filename: row.get(3)?,
        mime_type: row.get(4)?,
        blob_uuid: row.get(5)?,
        blob_state: AttachmentBlobState::from_db_str(&blob_state_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        imap_section: imap_section.unwrap_or_default(),
        remote_folder_name: row.get(8)?,
        uidvalidity: uidvalidity_raw.and_then(|v| u32::try_from(v).ok()),
        uid: uid_raw.and_then(|v| u32::try_from(v).ok()),
    })
}

/// Loads remote coordinates and current cache state for one message strictly on `ReadPool`.
pub(crate) fn load_message_fetch_target_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &MessageId,
) -> rusqlite::Result<Option<MessageFetchTarget>> {
    with_read_txn(conn, |conn| {
        conn.query_row(
            "SELECT \
                 m.message_id, \
                 m.standard_folder, \
                 m.remote_folder_name, \
                 m.uidvalidity, \
                 m.uid, \
                 m.is_unread, \
                 m.is_starred, \
                 m.has_attachments, \
                 m.snippet, \
                 m.body_state, \
                 mb.raw_plain, \
                 mb.raw_html \
             FROM messages m \
             LEFT JOIN message_bodies mb ON mb.message_id = m.message_id \
             WHERE m.account_id = ?1 AND m.message_id = ?2",
            params![account_id.as_str(), message_id.as_str()],
            |row| {
                let mid_raw: String = row.get(0)?;
                let folder_raw: String = row.get(1)?;
                let uidvalidity_raw: Option<i64> = row.get(3)?;
                let uid_raw: Option<i64> = row.get(4)?;
                let body_state_raw: String = row.get(9)?;
                Ok(MessageFetchTarget {
                    message_id: MessageId::parse(&mid_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    standard_folder: StandardFolder::from_db_str(&folder_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    remote_folder_name: row.get(2)?,
                    uidvalidity: uidvalidity_raw.and_then(|v| u32::try_from(v).ok()),
                    uid: uid_raw.and_then(|v| u32::try_from(v).ok()),
                    is_unread: row.get::<_, i64>(5)? != 0,
                    is_starred: row.get::<_, i64>(6)? != 0,
                    has_attachments: row.get::<_, i64>(7)? != 0,
                    snippet: row.get(8)?,
                    body_state: MessageBodyState::from_db_str(&body_state_raw)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    raw_plain: row.get(10)?,
                    raw_html: row.get(11)?,
                })
            },
        )
        .optional()
    })
}

impl SqliteStore {
    /// Atomically persists an on-demand fetched body (`message_bodies`, `body_state = 'Cached'`,
    /// `attachments`, and `messages_fts` `<= 256 KB` UTF-8) within a single `BEGIN IMMEDIATE` txn.
    pub async fn persist_fetched_body(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        parsed: ParsedMessage,
    ) -> Result<FetchedBodyDetail, CoreError> {
        if parsed.body_state != BodyState::Cached {
            return Err(CoreError::Validation("Message body unavailable"));
        }
        let acct_id = account_id.clone();
        let msg_id = message_id.clone();
        self.write_immediate_core("persist_fetched_body", move |conn| {
            let existing: Option<(String, String, String, String)> = conn
                .query_row(
                    "SELECT thread_id, from_name, from_address, subject \
                     FROM messages \
                     WHERE account_id = ?1 AND message_id = ?2",
                    params![acct_id.as_str(), msg_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("persist_fetched_body", &err))?;

            let Some((thread_id, from_name, from_address, subject)) = existing else {
                return Err(CoreError::Validation("Message not found"));
            };

            let now_ms = Timestamp::now().as_millisecond();
            upgrade_message_headers_only_to_cached_sync(
                conn,
                &acct_id,
                msg_id.as_str(),
                &from_name,
                &from_address,
                &subject,
                &parsed,
                now_ms,
            )
            .map_err(|err| CoreError::from_rusqlite("persist_fetched_body", &err))?;

            recompute_thread_aggregates_sync(conn, &thread_id, now_ms)
                .map_err(|err| CoreError::from_rusqlite("persist_fetched_body", &err))?;

            let body_plain =
                resolve_display_body_plain(parsed.raw_plain.as_deref(), parsed.raw_html.as_deref());
            let attachments = parsed
                .attachments
                .iter()
                .filter(|att| !att.is_inline)
                .map(|att| AttachmentSummary {
                    attachment_id: att.attachment_id.clone(),
                    filename: att.filename.clone(),
                    mime_type: att.mime_type.clone(),
                    size_bytes: att.size_bytes,
                    blob_state: match att.blob_state {
                        crate::sync::ingest::BlobState::RemoteOnly => {
                            AttachmentBlobState::RemoteOnly
                        }
                        crate::sync::ingest::BlobState::Cached => AttachmentBlobState::Cached,
                    },
                })
                .collect();

            Ok(FetchedBodyDetail {
                message_id: msg_id,
                body_state: MessageBodyState::Cached,
                body_plain,
                raw_plain: parsed.raw_plain,
                raw_html: parsed.raw_html,
                snippet: parsed.snippet,
                has_attachments: parsed.has_attachments,
                attachments,
            })
        })
        .await
    }

    /// Atomically marks a non-inline attachment as `Cached` with its persisted `blob_uuid`
    /// and verified byte size inside one `BEGIN IMMEDIATE` transaction.
    pub async fn mark_attachment_cached(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
        blob_uuid: &str,
        size_bytes: u64,
    ) -> Result<(), CoreError> {
        let acct_id = account_id.clone();
        let msg_id = message_id.clone();
        let att_id = attachment_id.clone();
        let blob_uuid = blob_uuid.to_owned();
        let size_i64 = i64::try_from(size_bytes).unwrap_or(i64::MAX);

        self.write_immediate_core("mark_attachment_cached", move |conn| {
            let updated = conn
                .execute(
                    "UPDATE attachments \
                     SET blob_uuid = ?1, blob_state = 'Cached', size_bytes = ?2 \
                     WHERE account_id = ?3 AND message_id = ?4 AND attachment_id = ?5",
                    params![
                        blob_uuid,
                        size_i64,
                        acct_id.as_str(),
                        msg_id.as_str(),
                        att_id.as_str(),
                    ],
                )
                .map_err(|err| CoreError::from_rusqlite("mark_attachment_cached", &err))?;

            if updated == 0 {
                return Err(CoreError::Validation("Attachment not found"));
            }
            Ok(())
        })
        .await
    }
}
