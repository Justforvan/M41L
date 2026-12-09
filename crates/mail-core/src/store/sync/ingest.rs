//! Transactional message ingestion and non-pending folder message cleanup.

use std::collections::HashSet;

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::threading::{
    RfcIdAliasMap, encode_json_string_list, find_jwz_candidate_threads_sync, normalize_rfc_id_key,
    recompute_thread_aggregates_sync,
};
use super::{IngestOutcome, ThreadMergeRecord};
use crate::domain::{AccountId, MessageId, OutboxId, PendingOpType, StandardFolder};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::fts::{sanitize_fts_body, upsert_message_fts_sync};
use crate::sync::ingest::{BodyState, ParsedMessage};
use crate::sync::threading::resolve_thread_candidates;

const EXPUNGE_TOMBSTONE_TTL_MS: i64 = 7 * 86_400_000;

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

            conn.execute(
                "DELETE FROM expunge_tombstones WHERE created_at_ms < ?1",
                rusqlite::params![now_ms.saturating_sub(EXPUNGE_TOMBSTONE_TTL_MS)],
            )
            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

            let mut needed_rfc: HashSet<String> = HashSet::new();
            let mut needed_irt: HashSet<String> = HashSet::new();
            for msg in &messages {
                if let Some(rfc) = msg
                    .rfc_message_id
                    .as_deref()
                    .and_then(normalize_rfc_id_key)
                {
                    needed_rfc.insert(rfc.clone());
                    needed_irt.insert(rfc);
                }
                if let Some(irt) = msg.in_reply_to.as_deref().and_then(normalize_rfc_id_key) {
                    needed_rfc.insert(irt);
                }
                for r in &msg.references {
                    if let Some(key) = normalize_rfc_id_key(r) {
                        needed_rfc.insert(key);
                    }
                }
            }
            let mut rfc_aliases =
                RfcIdAliasMap::load_rfc_message_ids(conn, &acct_id, needed_rfc)
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
            let mut irt_aliases = RfcIdAliasMap::load_in_reply_to(conn, &acct_id, needed_irt)
                .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

            for msg in messages {
                let existing: Option<(String, String, String, String, String, String)> = conn
                    .query_row(
                        "SELECT message_id, thread_id, body_state, from_name, from_address, subject \
                         FROM messages \
                         WHERE account_id = ?1 AND remote_folder_name = ?2 \
                           AND uidvalidity = ?3 AND uid = ?4",
                        rusqlite::params![
                            acct_id.as_str(),
                            msg.remote_folder_name,
                            msg.uidvalidity,
                            msg.uid,
                        ],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                if let Some((
                    existing_msg_id,
                    existing_thread_id,
                    existing_body_state,
                    existing_from_name,
                    existing_from_address,
                    existing_subject,
                )) = existing
                {
                    // Idempotent update: refresh flags without duplicating rows.
                    // Never overwrite flags while non-append pending_ops exist for this message.
                    let has_pending = has_pending_non_append_op_sync(conn, &acct_id, &existing_msg_id)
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
                        upgrade_message_headers_only_to_cached_sync(
                            conn,
                            &acct_id,
                            &existing_msg_id,
                            &existing_from_name,
                            &existing_from_address,
                            &existing_subject,
                            &msg,
                            now_ms,
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    }

                    recompute_thread_aggregates_sync(conn, &existing_thread_id, now_ms)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    reconcile_sent_outbox_for_msg(conn, &acct_id, &msg, &mut outcome)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    outcome.updated += 1;
                    continue;
                }

                // Rebind a detached (`uid IS NULL`) local row of the same folder by `rfc_message_id`
                // so `message_id`, `thread_id`, and blobs survive UIDVALIDITY resets and unresolved moves.
                if let Some(rfc_id) = msg.rfc_message_id.as_deref()
                    && let Some(detached) = find_detached_message_sync(
                        conn,
                        &acct_id,
                        &msg.remote_folder_name,
                        rfc_id,
                        &rfc_aliases,
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?
                {
                    let rebound_ops =
                        rebind_detached_message_sync(conn, &acct_id, &detached, &msg, now_ms)
                            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    if rebound_ops {
                        outcome.rebound_pending_ops = true;
                    }
                    let upgraded_to_cached =
                        detached.body_state == "HeadersOnly" && msg.body_state == BodyState::Cached;
                    if !upgraded_to_cached
                        && msg.attachments.iter().any(|att| att.blob_uuid.is_some())
                    {
                        outcome.orphaned_parsed_ids.push(msg.message_id.clone());
                    }
                    reconcile_sent_outbox_for_msg(conn, &acct_id, &msg, &mut outcome)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    outcome.updated += 1;
                    continue;
                }

                // A provider-synced Sent copy proves an `Uncertain` delivery landed: delete the
                // stranded outbox row so the banner clears, then ingest the message normally.
                reconcile_sent_outbox_for_msg(conn, &acct_id, &msg, &mut outcome)
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                // Adopt a local uid-less Sent row by `(account_id, rfc_message_id)` before JWZ
                // insertion so a provider-synced Sent copy never duplicates the local row.
                if msg.standard_folder == StandardFolder::Sent
                    && let Some(rfc_id) = msg.rfc_message_id.as_deref()
                    && let Some(local) =
                        find_local_sent_sync(conn, &acct_id, rfc_id, &rfc_aliases)
                            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?
                {
                    let rebound_ops = adopt_local_sent_sync(conn, &acct_id, &local, &msg, now_ms)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    if rebound_ops {
                        outcome.rebound_pending_ops = true;
                    }
                    rfc_aliases.record(rfc_id);
                    if msg.attachments.iter().any(|att| att.blob_uuid.is_some()) {
                        outcome.orphaned_parsed_ids.push(msg.message_id.clone());
                    }
                    outcome.updated += 1;
                    continue;
                }

                // Suppress late-arriving Sent or Trash copies of expunged uid-less/detached rows:
                // consume the folder-scoped tombstone, drop stale orphaned NULL-coord disposal ops,
                // skip insertion, and enqueue concrete remote disposal ops.
                if matches!(
                    msg.standard_folder,
                    StandardFolder::Sent | StandardFolder::Trash
                ) && let Some(norm_rfc) = msg
                    .rfc_message_id
                    .as_deref()
                    .and_then(normalize_rfc_id_key)
                {
                    let consumed = conn
                        .execute(
                            "DELETE FROM expunge_tombstones \
                             WHERE account_id = ?1 AND standard_folder = ?2 \
                               AND rfc_message_id_lower = ?3",
                            rusqlite::params![
                                acct_id.as_str(),
                                msg.standard_folder.as_db_str(),
                                &norm_rfc,
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    if consumed > 0 {
                        // Drop any stale orphaned NULL-coord disposal ops (e.g. deferred while the
                        // folder was unselectable) before enqueuing concrete ops so we never double-queue.
                        let dedup_sql = if msg.standard_folder == StandardFolder::Sent {
                            "DELETE FROM pending_ops \
                             WHERE account_id = ?1 AND message_id IS NULL AND source_uid IS NULL \
                               AND (source_remote_folder IS NULL OR source_remote_folder = ?2) \
                               AND op_type IN ('move_to_trash', 'expunge') \
                               AND LOWER(TRIM(rfc_message_id)) = ?3"
                        } else {
                            "DELETE FROM pending_ops \
                             WHERE account_id = ?1 AND message_id IS NULL AND source_uid IS NULL \
                               AND source_remote_folder = ?2 \
                               AND op_type IN ('move_to_trash', 'expunge') \
                               AND LOWER(TRIM(rfc_message_id)) = ?3"
                        };
                        conn.execute(
                            dedup_sql,
                            rusqlite::params![acct_id.as_str(), msg.remote_folder_name, &norm_rfc],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        if msg.attachments.iter().any(|att| att.blob_uuid.is_some()) {
                            outcome.orphaned_parsed_ids.push(msg.message_id.clone());
                        }
                        let ops: &[PendingOpType] = if msg.standard_folder == StandardFolder::Sent {
                            &[PendingOpType::MoveToTrash, PendingOpType::Expunge]
                        } else {
                            &[PendingOpType::Expunge]
                        };
                        for &op_type in ops {
                            conn.execute(
                                "INSERT INTO pending_ops ( \
                                    account_id, message_id, source_remote_folder, expected_uidvalidity, \
                                    source_uid, rfc_message_id, op_type, payload, created_at_ms \
                                 ) VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, '', ?7)",
                                rusqlite::params![
                                    acct_id.as_str(),
                                    msg.remote_folder_name,
                                    msg.uidvalidity,
                                    msg.uid,
                                    msg.rfc_message_id,
                                    op_type.as_db_str(),
                                    now_ms,
                                ],
                            )
                            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        }
                        outcome.rebound_pending_ops = true;
                        continue;
                    }
                }

                // Header-only JWZ-lite thread lookup strictly within `acct_id`.
                let candidate_threads = find_jwz_candidate_threads_sync(
                    conn,
                    &acct_id,
                    &msg,
                    &rfc_aliases,
                    &irt_aliases,
                )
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
                    // The partial unique index allows one QuickReply per account+thread. Demote
                    // older duplicates before the reparent so the merge never aborts ingestion.
                    let mut merge_threads = Vec::with_capacity(resolution.merged_thread_ids.len() + 1);
                    merge_threads.push(resolution.surviving_thread_id.clone());
                    merge_threads.extend(resolution.merged_thread_ids.iter().cloned());
                    let mut seen_threads = std::collections::HashSet::new();
                    merge_threads.retain(|tid| seen_threads.insert(tid.clone()));
                    let mut quick_replies: Vec<(String, i64)> = Vec::new();
                    {
                        let mut stmt = conn
                            .prepare(
                                "SELECT draft_id, updated_at_ms FROM local_drafts \
                                 WHERE account_id = ?1 AND thread_id = ?2 \
                                   AND draft_kind = 'QuickReply'",
                            )
                            .map_err(|e| {
                                CoreError::from_rusqlite("ingest_parsed_messages", &e)
                            })?;
                        for tid in &merge_threads {
                            let rows = stmt
                                .query_map(rusqlite::params![acct_id.as_str(), tid.as_str()], |row| {
                                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                                })
                                .map_err(|e| {
                                    CoreError::from_rusqlite("ingest_parsed_messages", &e)
                                })?;
                            quick_replies.extend(rows.collect::<rusqlite::Result<Vec<_>>>().map_err(
                                |e| CoreError::from_rusqlite("ingest_parsed_messages", &e),
                            )?);
                        }
                    }
                    // Newest wins: updated_at_ms DESC, then draft_id DESC.
                    quick_replies.sort_by(|a, b| {
                        a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))
                    });
                    if quick_replies.len() > 1 {
                        for (draft_id, _) in &quick_replies[..quick_replies.len() - 1] {
                            conn.execute(
                                "UPDATE local_drafts SET draft_kind = 'Composer' \
                                 WHERE draft_id = ?1",
                                rusqlite::params![draft_id],
                            )
                            .map_err(|e| {
                                CoreError::from_rusqlite("ingest_parsed_messages", &e)
                            })?;
                        }
                    }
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
                        // Reparent drafts in the same transaction before the absorbed thread disappears.
                        conn.execute(
                            "UPDATE local_drafts SET thread_id = ?1 \
                             WHERE thread_id = ?2 AND account_id = ?3",
                            rusqlite::params![
                                resolution.surviving_thread_id.as_str(),
                                merged_id.as_str(),
                                acct_id.as_str(),
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "UPDATE outbox_items SET thread_id = ?1 \
                             WHERE thread_id = ?2 AND account_id = ?3",
                            rusqlite::params![
                                resolution.surviving_thread_id.as_str(),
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

                let fts_body = if msg.body_state == BodyState::Cached {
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
                    sanitize_fts_body(msg.raw_plain.as_deref(), msg.raw_html.as_deref())
                } else {
                    String::new()
                };
                upsert_message_fts_sync(
                    conn,
                    msg.message_id.as_str(),
                    &msg.from_name,
                    &msg.from_address,
                    &msg.subject,
                    &fts_body,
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
                if let Some(rfc) = msg.rfc_message_id.as_deref() {
                    rfc_aliases.record(rfc);
                }
                if let Some(irt) = msg.in_reply_to.as_deref() {
                    irt_aliases.record(irt);
                }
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

struct DetachedMessageRow {
    message_id: String,
    thread_id: String,
    body_state: String,
    from_name: String,
    from_address: String,
    subject: String,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn upgrade_message_headers_only_to_cached_sync(
    conn: &SyncConnection,
    acct_id: &AccountId,
    existing_msg_id: &str,
    existing_from_name: &str,
    existing_from_address: &str,
    existing_subject: &str,
    msg: &ParsedMessage,
    now_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE messages SET body_state = 'Cached', snippet = ?1, \
         has_attachments = ?2, updated_at_ms = ?3 WHERE message_id = ?4",
        rusqlite::params![
            msg.snippet,
            i64::from(msg.has_attachments),
            now_ms,
            existing_msg_id,
        ],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![existing_msg_id, msg.raw_html, msg.raw_plain, now_ms],
    )?;
    let fts_body = sanitize_fts_body(msg.raw_plain.as_deref(), msg.raw_html.as_deref());
    upsert_message_fts_sync(
        conn,
        existing_msg_id,
        existing_from_name,
        existing_from_address,
        existing_subject,
        &fts_body,
    )?;
    conn.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        rusqlite::params![existing_msg_id],
    )?;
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
        )?;
    }
    Ok(())
}

struct LocalSentRow {
    message_id: String,
    thread_id: String,
    body_state: String,
    from_name: String,
    from_address: String,
    subject: String,
}

fn find_local_sent_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    rfc_message_id: &str,
    rfc_aliases: &RfcIdAliasMap,
) -> rusqlite::Result<Option<LocalSentRow>> {
    let aliases = rfc_aliases.aliases_for(rfc_message_id);
    if aliases.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT message_id, thread_id, body_state, from_name, from_address, subject \
         FROM messages \
         WHERE account_id = ?1 AND standard_folder IN ('sent', 'trash') \
           AND remote_folder_name IS NULL AND uid IS NULL \
           AND rfc_message_id = ?2 \
         ORDER BY message_id ASC LIMIT 1",
    )?;
    let mut best: Option<LocalSentRow> = None;
    for alias in aliases {
        if let Some(candidate) = stmt
            .query_row(rusqlite::params![account_id.as_str(), alias], |row| {
                Ok(LocalSentRow {
                    message_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    body_state: row.get(2)?,
                    from_name: row.get(3)?,
                    from_address: row.get(4)?,
                    subject: row.get(5)?,
                })
            })
            .optional()?
            && best
                .as_ref()
                .is_none_or(|cur| candidate.message_id < cur.message_id)
        {
            best = Some(candidate);
        }
    }
    Ok(best)
}

/// Binds a local uid-less Sent row to the synced remote coordinates without inserting a duplicate,
/// aligning `rfc_message_id` and `received_at`/`received_at_ms` to the server copy while
/// preserving pending local folder/flags and rebinding non-`append_to_sent` `NULL`-coord ops.
fn adopt_local_sent_sync(
    conn: &SyncConnection,
    acct_id: &AccountId,
    local: &LocalSentRow,
    msg: &ParsedMessage,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE messages SET remote_folder_name = ?1, uidvalidity = ?2, uid = ?3, \
                rfc_message_id = ?4, received_at = ?5, received_at_ms = ?6, \
                updated_at_ms = ?7 \
         WHERE message_id = ?8",
        rusqlite::params![
            msg.remote_folder_name,
            msg.uidvalidity,
            msg.uid,
            msg.rfc_message_id,
            msg.received_at,
            msg.received_at_ms,
            now_ms,
            &local.message_id,
        ],
    )?;
    let mut rebound_pending_ops = false;
    if has_pending_non_append_op_sync(conn, acct_id, &local.message_id)? {
        let updated = conn.execute(
            "UPDATE pending_ops \
             SET source_remote_folder = ?1, expected_uidvalidity = ?2, source_uid = ?3 \
             WHERE account_id = ?4 AND message_id = ?5 \
               AND op_type != 'append_to_sent' AND source_uid IS NULL \
               AND (source_remote_folder IS NULL OR source_remote_folder = ?1)",
            rusqlite::params![
                msg.remote_folder_name,
                msg.uidvalidity,
                msg.uid,
                acct_id.as_str(),
                &local.message_id,
            ],
        )?;
        rebound_pending_ops = updated > 0;
    } else {
        conn.execute(
            "UPDATE messages SET standard_folder = 'sent', is_unread = ?1, is_starred = ?2 \
             WHERE message_id = ?3",
            rusqlite::params![
                i64::from(msg.is_unread),
                i64::from(msg.is_starred),
                &local.message_id,
            ],
        )?;
    }
    if local.body_state == "HeadersOnly" && msg.body_state == BodyState::Cached {
        upgrade_message_headers_only_to_cached_sync(
            conn,
            acct_id,
            &local.message_id,
            &local.from_name,
            &local.from_address,
            &local.subject,
            msg,
            now_ms,
        )?;
    }
    recompute_thread_aggregates_sync(conn, &local.thread_id, now_ms)?;
    Ok(rebound_pending_ops)
}

fn reconcile_sent_outbox_for_msg(
    conn: &SyncConnection,
    account_id: &AccountId,
    msg: &ParsedMessage,
    outcome: &mut IngestOutcome,
) -> rusqlite::Result<()> {
    if msg.standard_folder == StandardFolder::Sent
        && let Some(rfc_id) = msg.rfc_message_id.as_deref()
        && let Some(reconciled) = reconcile_uncertain_outbox_sync(conn, account_id, rfc_id)?
    {
        outcome.reconciled_outbox_ids.push(reconciled);
    }
    Ok(())
}

/// Deletes the `Uncertain` outbox row whose Message-ID the provider just synced in Sent.
fn reconcile_uncertain_outbox_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    rfc_message_id: &str,
) -> rusqlite::Result<Option<OutboxId>> {
    let Some(norm_rfc) = normalize_rfc_id_key(rfc_message_id) else {
        return Ok(None);
    };
    let raw: Option<String> = conn
        .query_row(
            "SELECT outbox_id FROM outbox_items \
             WHERE account_id = ?1 AND LOWER(TRIM(rfc_message_id)) = ?2 AND state = 'uncertain' \
             ORDER BY created_at_ms ASC, outbox_id ASC LIMIT 1",
            rusqlite::params![account_id.as_str(), norm_rfc],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    conn.execute(
        "DELETE FROM outbox_items WHERE outbox_id = ?1",
        rusqlite::params![&raw],
    )?;
    Ok(OutboxId::parse(&raw).ok())
}

fn find_detached_message_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    rfc_message_id: &str,
    rfc_aliases: &RfcIdAliasMap,
) -> rusqlite::Result<Option<DetachedMessageRow>> {
    let aliases = rfc_aliases.aliases_for(rfc_message_id);
    if aliases.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT message_id, thread_id, body_state, from_name, from_address, subject \
         FROM messages \
         WHERE account_id = ?1 AND remote_folder_name = ?2 AND uid IS NULL \
           AND rfc_message_id = ?3 \
         ORDER BY message_id ASC LIMIT 1",
    )?;
    let mut best: Option<DetachedMessageRow> = None;
    for alias in aliases {
        if let Some(candidate) = stmt
            .query_row(
                rusqlite::params![account_id.as_str(), remote_folder_name, alias],
                |row| {
                    Ok(DetachedMessageRow {
                        message_id: row.get(0)?,
                        thread_id: row.get(1)?,
                        body_state: row.get(2)?,
                        from_name: row.get(3)?,
                        from_address: row.get(4)?,
                        subject: row.get(5)?,
                    })
                },
            )
            .optional()?
            && best
                .as_ref()
                .is_none_or(|cur| candidate.message_id < cur.message_id)
        {
            best = Some(candidate);
        }
    }
    Ok(best)
}

/// Binds a detached row to the fetched `(uidvalidity, uid)`, rewrites its queued ops to match,
/// upgrades `HeadersOnly -> Cached` when a full body arrived, and refreshes flags + `standard_folder`
/// only when no op is pending (pending guard). Returns `true` if queued `pending_ops` were rebound.
fn rebind_detached_message_sync(
    conn: &SyncConnection,
    acct_id: &AccountId,
    detached: &DetachedMessageRow,
    msg: &ParsedMessage,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE messages SET uidvalidity = ?1, uid = ?2, updated_at_ms = ?3 WHERE message_id = ?4",
        rusqlite::params![msg.uidvalidity, msg.uid, now_ms, &detached.message_id],
    )?;
    let mut rebound_pending_ops = false;
    if has_pending_non_append_op_sync(conn, acct_id, &detached.message_id)? {
        let updated = conn.execute(
            "UPDATE pending_ops \
             SET source_remote_folder = ?1, expected_uidvalidity = ?2, source_uid = ?3 \
             WHERE account_id = ?4 AND message_id = ?5 \
               AND op_type != 'append_to_sent' AND source_uid IS NULL \
               AND (source_remote_folder IS NULL OR source_remote_folder = ?1)",
            rusqlite::params![
                msg.remote_folder_name,
                msg.uidvalidity,
                msg.uid,
                acct_id.as_str(),
                &detached.message_id,
            ],
        )?;
        rebound_pending_ops = updated > 0;
    } else {
        conn.execute(
            "UPDATE messages SET is_unread = ?1, is_starred = ?2, standard_folder = ?3 \
             WHERE message_id = ?4",
            rusqlite::params![
                i64::from(msg.is_unread),
                i64::from(msg.is_starred),
                msg.standard_folder.as_db_str(),
                &detached.message_id,
            ],
        )?;
    }
    if detached.body_state == "HeadersOnly" && msg.body_state == BodyState::Cached {
        upgrade_message_headers_only_to_cached_sync(
            conn,
            acct_id,
            &detached.message_id,
            &detached.from_name,
            &detached.from_address,
            &detached.subject,
            msg,
            now_ms,
        )?;
    }
    recompute_thread_aggregates_sync(conn, &detached.thread_id, now_ms)?;
    Ok(rebound_pending_ops)
}

const NOT_PENDING: &str =
    "message_id NOT IN (SELECT message_id FROM pending_ops WHERE message_id IS NOT NULL)";

/// UIDVALIDITY reset: detaches non-pending rows of the folder that carry an `rfc_message_id`
/// (`uid`/`uidvalidity = NULL`) and deletes non-pending rows without one. When `exclude_uidvalidity`
/// is `Some(uv)`, already-ingested rows of epoch `uv` are left untouched on retry cycles.
pub(crate) fn detach_folder_messages_for_reset_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    exclude_uidvalidity: Option<u32>,
) -> rusqlite::Result<Vec<MessageId>> {
    let now_ms = Timestamp::now().as_millisecond();
    let deleted = match exclude_uidvalidity {
        Some(new_uv) => {
            let rows: Vec<(String, String)> = {
                let mut stmt = conn.prepare(&format!(
                    "SELECT message_id, thread_id FROM messages \
                     WHERE account_id = ?1 AND remote_folder_name = ?2 \
                       AND rfc_message_id IS NULL \
                       AND (uidvalidity IS NULL OR uidvalidity != ?3) \
                       AND {NOT_PENDING}"
                ))?;
                stmt.query_map(
                    rusqlite::params![account_id.as_str(), remote_folder_name, new_uv],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
                .collect::<rusqlite::Result<_>>()?
            };
            delete_message_rows_sync(conn, rows, now_ms)?
        }
        None => delete_folder_messages_where_sync(
            conn,
            account_id,
            remote_folder_name,
            "rfc_message_id IS NULL",
            now_ms,
        )?,
    };
    match exclude_uidvalidity {
        Some(new_uv) => {
            conn.execute(
                &format!(
                    "UPDATE messages SET uid = NULL, uidvalidity = NULL, updated_at_ms = ?1 \
                     WHERE account_id = ?2 AND remote_folder_name = ?3 \
                       AND (uidvalidity IS NULL OR uidvalidity != ?4) \
                       AND {NOT_PENDING}"
                ),
                rusqlite::params![now_ms, account_id.as_str(), remote_folder_name, new_uv],
            )?;
        }
        None => {
            conn.execute(
                &format!(
                    "UPDATE messages SET uid = NULL, uidvalidity = NULL, updated_at_ms = ?1 \
                     WHERE account_id = ?2 AND remote_folder_name = ?3 AND {NOT_PENDING}"
                ),
                rusqlite::params![now_ms, account_id.as_str(), remote_folder_name],
            )?;
        }
    }
    Ok(deleted)
}

/// Deletes rows of the folder still detached (`uid IS NULL`) and not referenced by `pending_ops`.
pub(crate) fn purge_detached_folder_messages_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
) -> rusqlite::Result<Vec<MessageId>> {
    let now_ms = Timestamp::now().as_millisecond();
    delete_folder_messages_where_sync(conn, account_id, remote_folder_name, "uid IS NULL", now_ms)
}

/// Read-only check for non-pending bound rows whose UID disappeared from `live_uids`.
pub(super) fn has_vanished_folder_messages_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    uidvalidity: u32,
    live_uids: &HashSet<u32>,
) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!(
        "SELECT uid FROM messages \
         WHERE account_id = ?1 AND remote_folder_name = ?2 \
           AND uidvalidity = ?3 AND uid IS NOT NULL AND {NOT_PENDING}"
    ))?;
    let mut rows = stmt.query(rusqlite::params![
        account_id.as_str(),
        remote_folder_name,
        uidvalidity
    ])?;
    while let Some(row) = rows.next()? {
        let uid_raw: i64 = row.get(0)?;
        if u32::try_from(uid_raw)
            .ok()
            .is_none_or(|uid| !live_uids.contains(&uid))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Deletes non-pending bound rows in `(account_id, remote_folder_name, uidvalidity)` whose
/// `uid` is absent from `live_uids`, recomputing/pruning affected threads.
pub(super) fn prune_vanished_folder_messages_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    uidvalidity: u32,
    live_uids: &HashSet<u32>,
) -> rusqlite::Result<Vec<MessageId>> {
    let rows: Vec<(String, String, i64)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT message_id, thread_id, uid FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2 \
               AND uidvalidity = ?3 AND uid IS NOT NULL AND {NOT_PENDING}"
        ))?;
        stmt.query_map(
            rusqlite::params![account_id.as_str(), remote_folder_name, uidvalidity],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .collect::<rusqlite::Result<_>>()?
    };
    let now_ms = Timestamp::now().as_millisecond();
    let mut threads = std::collections::BTreeSet::new();
    let mut deleted = Vec::new();
    for (message_id, thread_id, uid_raw) in rows {
        if u32::try_from(uid_raw)
            .ok()
            .is_some_and(|uid| live_uids.contains(&uid))
        {
            continue;
        }
        conn.execute(
            "DELETE FROM messages WHERE message_id = ?1",
            rusqlite::params![message_id],
        )?;
        threads.insert(thread_id);
        if let Ok(id) = MessageId::parse(&message_id) {
            deleted.push(id);
        }
    }
    for thread_id in threads {
        recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
    }
    Ok(deleted)
}

/// Deletes non-pending folder rows matching `extra_predicate` (a static SQL fragment),
/// recomputing/pruning affected threads.
fn delete_folder_messages_where_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    extra_predicate: &'static str,
    now_ms: i64,
) -> rusqlite::Result<Vec<MessageId>> {
    let rows: Vec<(String, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT message_id, thread_id FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2 AND {extra_predicate} \
               AND {NOT_PENDING}"
        ))?;
        stmt.query_map(
            rusqlite::params![account_id.as_str(), remote_folder_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?
    };
    delete_message_rows_sync(conn, rows, now_ms)
}

fn delete_message_rows_sync(
    conn: &SyncConnection,
    rows: Vec<(String, String)>,
    now_ms: i64,
) -> rusqlite::Result<Vec<MessageId>> {
    let mut threads = std::collections::BTreeSet::new();
    let mut deleted = Vec::with_capacity(rows.len());
    for (message_id, thread_id) in rows {
        conn.execute(
            "DELETE FROM messages WHERE message_id = ?1",
            rusqlite::params![message_id],
        )?;
        threads.insert(thread_id);
        if let Ok(id) = MessageId::parse(&message_id) {
            deleted.push(id);
        }
    }
    for thread_id in threads {
        recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
    }
    Ok(deleted)
}

fn has_pending_non_append_op_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &str,
) -> rusqlite::Result<bool> {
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
        "SELECT 1 FROM pending_ops \
         WHERE account_id = ?1 AND message_id = ?2 AND op_type != 'append_to_sent' \
         LIMIT 1",
        rusqlite::params![account_id.as_str(), message_id],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
}
