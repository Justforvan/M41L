//! Transactional message ingestion and non-pending folder message cleanup.

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::threading::{
    encode_json_string_list, find_jwz_candidate_threads_sync, recompute_thread_aggregates_sync,
};
use super::{IngestOutcome, ThreadMergeRecord};
use crate::domain::AccountId;
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::sync::ingest::{BodyState, ParsedMessage};
use crate::sync::threading::resolve_thread_candidates;

impl SqliteStore {
    /// Atomically ingests a batch of parsed IMAP messages into `threads`, `messages`,
    /// `message_bodies`, and `attachments` with header-only JWZ-lite threading and deterministic
    /// earliest-UUIDv7 merges.
    pub async fn ingest_parsed_messages(
        &self,
        account_id: &AccountId,
        messages: Vec<ParsedMessage>,
    ) -> Result<IngestOutcome, CoreError> {
        if messages.is_empty() {
            return Ok(IngestOutcome::default());
        }
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("ingest_parsed_messages", move |conn| {
            let mut outcome = IngestOutcome::default();

            for msg in messages {
                let existing: Option<(String, String, String)> = conn
                    .query_row(
                        "SELECT message_id, thread_id, body_state \
                         FROM messages \
                         WHERE account_id = ?1 AND remote_folder_name = ?2 \
                           AND uidvalidity = ?3 AND uid = ?4",
                        rusqlite::params![
                            acct_id.as_str(),
                            msg.remote_folder_name,
                            msg.uidvalidity,
                            msg.uid,
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                if let Some((existing_msg_id, existing_thread_id, existing_body_state)) = existing {
                    // Idempotent update: refresh flags without duplicating rows.
                    // Never overwrite flags if a future Story 2.3 pending_ops row exists for this message.
                    let has_pending = has_pending_op_sync(conn, &existing_msg_id)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    if !has_pending {
                        conn.execute(
                            "UPDATE messages SET is_unread = ?1, is_starred = ?2, updated_at_ms = ?3 \
                             WHERE message_id = ?4",
                            rusqlite::params![
                                i64::from(msg.is_unread),
                                i64::from(msg.is_starred),
                                now_ms,
                                existing_msg_id,
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    }

                    // Upgrade HeadersOnly -> Cached if we now fetched a full body.
                    if existing_body_state == "HeadersOnly" && msg.body_state == BodyState::Cached {
                        conn.execute(
                            "UPDATE messages SET body_state = 'Cached', snippet = ?1, \
                             has_attachments = ?2, updated_at_ms = ?3 WHERE message_id = ?4",
                            rusqlite::params![
                                msg.snippet,
                                i64::from(msg.has_attachments),
                                now_ms,
                                existing_msg_id,
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "INSERT OR REPLACE INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                             VALUES (?1, ?2, ?3, ?4)",
                            rusqlite::params![existing_msg_id, msg.raw_html, msg.raw_plain, now_ms],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "DELETE FROM attachments WHERE message_id = ?1",
                            rusqlite::params![existing_msg_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        for att in &msg.attachments {
                            conn.execute(
                                "INSERT INTO attachments ( \
                                    attachment_id, account_id, message_id, content_id, \
                                    filename, mime_type, size_bytes, is_inline, \
                                    blob_uuid, blob_state, imap_section \
                                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                                rusqlite::params![
                                    att.attachment_id.as_str(),
                                    acct_id.as_str(),
                                    existing_msg_id,
                                    att.content_id,
                                    att.filename,
                                    att.mime_type,
                                    att.size_bytes as i64,
                                    i64::from(att.is_inline),
                                    att.blob_uuid,
                                    att.blob_state.as_db_str(),
                                    att.imap_section,
                                ],
                            )
                            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        }
                    }

                    recompute_thread_aggregates_sync(conn, &existing_thread_id, now_ms)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    outcome.updated += 1;
                    continue;
                }

                // Header-only JWZ-lite thread lookup strictly within `acct_id`.
                let candidate_threads = find_jwz_candidate_threads_sync(conn, &acct_id, &msg)
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                let resolution = resolve_thread_candidates(&candidate_threads);

                if resolution.created_new_thread {
                    conn.execute(
                        "INSERT INTO threads ( \
                            thread_id, account_id, subject, snippet, \
                            latest_message_at, latest_message_at_ms, \
                            is_unread, is_starred, message_count, created_at_ms, updated_at_ms \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9)",
                        rusqlite::params![
                            resolution.surviving_thread_id.as_str(),
                            acct_id.as_str(),
                            msg.subject,
                            msg.snippet,
                            msg.received_at,
                            msg.received_at_ms,
                            i64::from(msg.is_unread),
                            i64::from(msg.is_starred),
                            now_ms,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                } else if !resolution.merged_thread_ids.is_empty() {
                    for merged_id in &resolution.merged_thread_ids {
                        conn.execute(
                            "UPDATE messages SET thread_id = ?1, updated_at_ms = ?2 \
                             WHERE thread_id = ?3 AND account_id = ?4",
                            rusqlite::params![
                                resolution.surviving_thread_id.as_str(),
                                now_ms,
                                merged_id.as_str(),
                                acct_id.as_str(),
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "DELETE FROM threads WHERE thread_id = ?1 AND account_id = ?2",
                            rusqlite::params![merged_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    }
                    outcome.merges.push(ThreadMergeRecord {
                        account_id: acct_id.clone(),
                        surviving_thread_id: resolution.surviving_thread_id.clone(),
                        merged_thread_ids: resolution.merged_thread_ids.clone(),
                    });
                }

                let refs_json = encode_json_string_list(&msg.references);
                let to_json = encode_json_string_list(&msg.to_addresses);
                let cc_json = encode_json_string_list(&msg.cc_addresses);

                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, \
                        remote_folder_name, uidvalidity, uid, \
                        rfc_message_id, in_reply_to, references_json, \
                        from_name, from_address, to_json, cc_json, \
                        delivered_to, reply_to, subject, snippet, \
                        received_at, received_at_ms, size_bytes, \
                        is_unread, is_starred, has_attachments, \
                        body_state, bodystructure_json, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, \
                        ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
                        ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?27 \
                     )",
                    rusqlite::params![
                        msg.message_id.as_str(),
                        acct_id.as_str(),
                        resolution.surviving_thread_id.as_str(),
                        msg.standard_folder.as_db_str(),
                        msg.remote_folder_name,
                        msg.uidvalidity,
                        msg.uid,
                        msg.rfc_message_id,
                        msg.in_reply_to,
                        refs_json,
                        msg.from_name,
                        msg.from_address,
                        to_json,
                        cc_json,
                        msg.delivered_to,
                        msg.reply_to,
                        msg.subject,
                        msg.snippet,
                        msg.received_at,
                        msg.received_at_ms,
                        msg.size_bytes as i64,
                        i64::from(msg.is_unread),
                        i64::from(msg.is_starred),
                        i64::from(msg.has_attachments),
                        msg.body_state.as_db_str(),
                        msg.bodystructure_json,
                        now_ms,
                    ],
                )
                .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                if msg.body_state == BodyState::Cached {
                    conn.execute(
                        "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![
                            msg.message_id.as_str(),
                            msg.raw_html,
                            msg.raw_plain,
                            now_ms,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                }

                for att in &msg.attachments {
                    conn.execute(
                        "INSERT INTO attachments ( \
                            attachment_id, account_id, message_id, content_id, \
                            filename, mime_type, size_bytes, is_inline, \
                            blob_uuid, blob_state, imap_section \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        rusqlite::params![
                            att.attachment_id.as_str(),
                            acct_id.as_str(),
                            msg.message_id.as_str(),
                            att.content_id,
                            att.filename,
                            att.mime_type,
                            att.size_bytes as i64,
                            i64::from(att.is_inline),
                            att.blob_uuid,
                            att.blob_state.as_db_str(),
                            att.imap_section,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                }

                recompute_thread_aggregates_sync(
                    conn,
                    resolution.surviving_thread_id.as_str(),
                    now_ms,
                )
                .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                outcome.inserted += 1;
            }

            Ok(outcome)
        })
        .await
    }
}

/// Clears non-pending local message rows belonging to `(account_id, old_remote_folder_name)`,
/// prunes any `threads` that become empty, and recomputes aggregates for surviving multi-folder threads.
pub(crate) fn clear_non_pending_folder_messages_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    old_remote_folder_name: &str,
) -> rusqlite::Result<()> {
    let has_pending_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_ops'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();

    let affected_threads: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2",
        )?;
        stmt.query_map(
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if has_pending_table {
        conn.execute(
            "DELETE FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2 \
               AND message_id NOT IN (SELECT message_id FROM pending_ops WHERE message_id IS NOT NULL)",
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
        )?;
    } else {
        conn.execute(
            "DELETE FROM messages WHERE account_id = ?1 AND remote_folder_name = ?2",
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
        )?;
    }

    conn.execute(
        "DELETE FROM threads \
         WHERE account_id = ?1 \
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.thread_id = threads.thread_id)",
        rusqlite::params![account_id.as_str()],
    )?;

    let now_ms = Timestamp::now().as_millisecond();
    for thread_id in affected_threads {
        let still_exists: bool = conn
            .query_row(
                "SELECT 1 FROM threads WHERE thread_id = ?1",
                rusqlite::params![thread_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if still_exists {
            recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
        }
    }

    Ok(())
}

fn has_pending_op_sync(conn: &SyncConnection, message_id: &str) -> rusqlite::Result<bool> {
    let has_pending_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_ops'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_pending_table {
        return Ok(false);
    }
    conn.query_row(
        "SELECT 1 FROM pending_ops WHERE message_id = ?1 LIMIT 1",
        rusqlite::params![message_id],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
}
