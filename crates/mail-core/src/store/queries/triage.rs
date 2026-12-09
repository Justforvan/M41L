//! Transactional scoped thread triage updates and durable FIFO `pending_ops` persistence.

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, params};

use crate::domain::{
    AccountId, MessageId, OutboxId, PendingOpType, StandardFolder, ThreadId, ThreadTriageAction,
    TriageOutcome, canonical_remote_folder_name,
};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::sync::recompute_thread_aggregates_sync;

struct TriageCandidate {
    message_id: String,
    remote_folder_name: Option<String>,
    uidvalidity: Option<i64>,
    uid: Option<i64>,
    rfc_message_id: Option<String>,
    is_unread: bool,
    is_starred: bool,
}

impl SqliteStore {
    /// Atomically applies a scoped `ThreadTriageAction` to local `messages`, appends FIFO
    /// `pending_ops` rows, and recomputes/prunes `threads` aggregates in one `BEGIN IMMEDIATE`
    /// transaction.
    ///
    /// Returns `(TriageOutcome, expunged_message_ids)` so callers can safely clean up deleted
    /// message blob directories after commit. For `ExpungeFromTrash`, queued `append_to_sent` ops
    /// for expunged messages are also cancelled while discarding their `outbox_id`s; callers
    /// needing immediate `outbox_blobs/` cleanup should use
    /// `apply_thread_triage_with_outbox_cleanup` or `CoreHandle::triage_thread`.
    pub async fn apply_thread_triage(
        &self,
        account_id: &AccountId,
        thread_id: &ThreadId,
        active_folder: StandardFolder,
        action: ThreadTriageAction,
    ) -> Result<(TriageOutcome, Vec<MessageId>), CoreError> {
        let (outcome, expunged_ids, _) = self
            .apply_thread_triage_with_outbox_cleanup(account_id, thread_id, active_folder, action)
            .await?;
        Ok((outcome, expunged_ids))
    }

    /// Same as `apply_thread_triage`, also returning `outbox_id`s of queued `append_to_sent` ops
    /// cancelled during `ExpungeFromTrash` so callers can purge `outbox_blobs/` post-commit.
    pub(crate) async fn apply_thread_triage_with_outbox_cleanup(
        &self,
        account_id: &AccountId,
        thread_id: &ThreadId,
        active_folder: StandardFolder,
        action: ThreadTriageAction,
    ) -> Result<(TriageOutcome, Vec<MessageId>, Vec<OutboxId>), CoreError> {
        validate_triage_request(active_folder, action)?;

        let acct_id = account_id.clone();
        let tid = thread_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("apply_thread_triage", move |conn| {
            let candidates = load_triage_candidates(conn, &acct_id, &tid, active_folder, action)
                .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;

            let mut affected_messages: u64 = 0;
            let mut enqueued_ops: u64 = 0;
            let mut expunged_ids: Vec<MessageId> = Vec::new();
            let mut cancelled_outbox_ids: Vec<OutboxId> = Vec::new();

            match action {
                ThreadTriageAction::ArchiveThreadInboxOnly => {
                    for msg in &candidates {
                        conn.execute(
                            "UPDATE messages SET standard_folder = 'archive', updated_at_ms = ?1 \
                             WHERE message_id = ?2",
                            params![now_ms, msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        insert_pending_op(conn, &acct_id, msg, PendingOpType::Archive, "", now_ms)
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
                ThreadTriageAction::MoveToTrash => {
                    for msg in &candidates {
                        conn.execute(
                            "UPDATE messages SET standard_folder = 'trash', updated_at_ms = ?1 \
                             WHERE message_id = ?2",
                            params![now_ms, msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        insert_pending_op(
                            conn,
                            &acct_id,
                            msg,
                            PendingOpType::MoveToTrash,
                            "",
                            now_ms,
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
                ThreadTriageAction::MarkNotJunk => {
                    for msg in &candidates {
                        conn.execute(
                            "UPDATE messages SET standard_folder = 'inbox', updated_at_ms = ?1 \
                             WHERE message_id = ?2",
                            params![now_ms, msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        insert_pending_op(
                            conn,
                            &acct_id,
                            msg,
                            PendingOpType::MarkNotJunk,
                            "",
                            now_ms,
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
                ThreadTriageAction::SetRead(read) => {
                    let target_is_unread = !read;
                    let payload = if read { "true" } else { "false" };
                    for msg in &candidates {
                        if msg.is_unread == target_is_unread {
                            continue;
                        }
                        conn.execute(
                            "UPDATE messages SET is_unread = ?1, updated_at_ms = ?2 \
                             WHERE message_id = ?3",
                            params![i64::from(target_is_unread), now_ms, msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        insert_pending_op(
                            conn,
                            &acct_id,
                            msg,
                            PendingOpType::SetRead,
                            payload,
                            now_ms,
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
                ThreadTriageAction::SetStarred(starred) => {
                    let payload = if starred { "true" } else { "false" };
                    for msg in &candidates {
                        if msg.is_starred == starred {
                            continue;
                        }
                        conn.execute(
                            "UPDATE messages SET is_starred = ?1, updated_at_ms = ?2 \
                             WHERE message_id = ?3",
                            params![i64::from(starred), now_ms, msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        insert_pending_op(
                            conn,
                            &acct_id,
                            msg,
                            PendingOpType::SetStarred,
                            payload,
                            now_ms,
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
                ThreadTriageAction::ExpungeFromTrash => {
                    let mut mapped_sent: Option<String> = None;
                    let mut mapped_trash: Option<String> = None;
                    if candidates.iter().any(|msg| msg.uid.is_none()) {
                        let mut stmt = conn
                            .prepare(
                                "SELECT standard_folder, remote_folder_name FROM folder_mappings \
                                 WHERE account_id = ?1 AND standard_folder IN ('sent', 'trash')",
                            )
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        let rows = stmt
                            .query_map(params![acct_id.as_str()], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        for row in rows {
                            let (std_folder, remote_name) = row
                                .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                            let canonical = canonical_remote_folder_name(&remote_name);
                            match std_folder.as_str() {
                                "sent" => mapped_sent = Some(canonical),
                                "trash" => mapped_trash = Some(canonical),
                                _ => {}
                            }
                        }
                    }

                    for msg in &candidates {
                        // Cancel queued append_to_sent ops before DELETE triggers ON DELETE SET NULL
                        // so expunged local Sent rows never upload `sent.eml`.
                        let raw_outbox_ids: Vec<String> = {
                            let mut stmt = conn
                                .prepare(
                                    "SELECT outbox_id FROM pending_ops \
                                     WHERE account_id = ?1 AND message_id = ?2 \
                                       AND op_type = 'append_to_sent' AND outbox_id IS NOT NULL",
                                )
                                .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                            stmt.query_map(params![acct_id.as_str(), msg.message_id], |row| {
                                row.get(0)
                            })
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?
                        };
                        for raw_id in raw_outbox_ids {
                            if let Ok(outbox_id) = OutboxId::parse(&raw_id) {
                                cancelled_outbox_ids.push(outbox_id);
                            }
                        }
                        conn.execute(
                            "DELETE FROM pending_ops \
                             WHERE account_id = ?1 AND message_id = ?2 \
                               AND op_type = 'append_to_sent'",
                            params![acct_id.as_str(), msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;

                        // Record a folder-scoped suppression tombstone for uid-less/detached Sent
                        // or Trash rows so late remote copies are expunged instead of resurrected.
                        if msg.uid.is_none()
                            && let Some(rfc_lower) = msg
                                .rfc_message_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|id| !id.is_empty())
                                .map(str::to_ascii_lowercase)
                        {
                            let tombstone_folder = match msg.remote_folder_name.as_deref() {
                                None => Some(StandardFolder::Sent),
                                Some(remote) => {
                                    let canonical = canonical_remote_folder_name(remote);
                                    if mapped_sent.as_deref() == Some(canonical.as_str()) {
                                        Some(StandardFolder::Sent)
                                    } else if mapped_trash.as_deref() == Some(canonical.as_str()) {
                                        Some(StandardFolder::Trash)
                                    } else {
                                        None
                                    }
                                }
                            };
                            if let Some(tombstone_folder) = tombstone_folder {
                                conn.execute(
                                    "INSERT INTO expunge_tombstones ( \
                                        account_id, standard_folder, rfc_message_id_lower, \
                                        created_at_ms \
                                     ) VALUES (?1, ?2, ?3, ?4) \
                                     ON CONFLICT(account_id, standard_folder, rfc_message_id_lower) \
                                     DO UPDATE SET created_at_ms = excluded.created_at_ms",
                                    params![
                                        acct_id.as_str(),
                                        tombstone_folder.as_db_str(),
                                        rfc_lower,
                                        now_ms,
                                    ],
                                )
                                .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                            }
                        }

                        // Insert durable pending_op first; DELETE FROM messages triggers ON DELETE SET NULL
                        // on pending_ops.message_id while preserving all remote coordinates for replay.
                        insert_pending_op(conn, &acct_id, msg, PendingOpType::Expunge, "", now_ms)
                            .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        conn.execute(
                            "DELETE FROM messages WHERE message_id = ?1",
                            params![msg.message_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
                        if let Ok(parsed_id) = MessageId::parse(&msg.message_id) {
                            expunged_ids.push(parsed_id);
                        }
                        affected_messages += 1;
                        enqueued_ops += 1;
                    }
                }
            }

            if affected_messages > 0 {
                recompute_thread_aggregates_sync(conn, tid.as_str(), now_ms)
                    .map_err(|e| CoreError::from_rusqlite("apply_thread_triage", &e))?;
            }

            Ok((
                TriageOutcome {
                    affected_messages,
                    enqueued_ops,
                },
                expunged_ids,
                cancelled_outbox_ids,
            ))
        })
        .await
    }
}

fn validate_triage_request(
    active_folder: StandardFolder,
    action: ThreadTriageAction,
) -> Result<(), CoreError> {
    if active_folder == StandardFolder::Drafts {
        return Err(CoreError::Validation(
            "Triage actions are not supported in Drafts",
        ));
    }
    match action {
        ThreadTriageAction::ArchiveThreadInboxOnly if active_folder != StandardFolder::Inbox => {
            Err(CoreError::Validation("Archive is only available in Inbox"))
        }
        ThreadTriageAction::MoveToTrash if active_folder == StandardFolder::Trash => Err(
            CoreError::Validation("Use ExpungeFromTrash to delete messages in Trash"),
        ),
        ThreadTriageAction::MarkNotJunk if active_folder != StandardFolder::Junk => Err(
            CoreError::Validation("Mark Not Junk is only available in Junk"),
        ),
        ThreadTriageAction::ExpungeFromTrash if active_folder != StandardFolder::Trash => Err(
            CoreError::Validation("Permanent delete is only available in Trash"),
        ),
        _ => Ok(()),
    }
}

fn load_triage_candidates(
    conn: &SyncConnection,
    account_id: &AccountId,
    thread_id: &ThreadId,
    active_folder: StandardFolder,
    action: ThreadTriageAction,
) -> rusqlite::Result<Vec<TriageCandidate>> {
    let base_select = "SELECT message_id, remote_folder_name, uidvalidity, uid, \
                              rfc_message_id, is_unread, is_starred \
                       FROM messages \
                       WHERE account_id = ?1 AND thread_id = ?2 AND ";

    let (sql, folder_param): (String, Option<&'static str>) = match action {
        ThreadTriageAction::ArchiveThreadInboxOnly => (
            format!(
                "{base_select}standard_folder = 'inbox' ORDER BY received_at_ms ASC, message_id ASC"
            ),
            None,
        ),
        ThreadTriageAction::MoveToTrash => (
            format!(
                "{base_select}standard_folder = ?3 ORDER BY received_at_ms ASC, message_id ASC"
            ),
            Some(active_folder.as_db_str()),
        ),
        ThreadTriageAction::MarkNotJunk => (
            format!(
                "{base_select}standard_folder = 'junk' ORDER BY received_at_ms ASC, message_id ASC"
            ),
            None,
        ),
        ThreadTriageAction::ExpungeFromTrash => (
            format!(
                "{base_select}standard_folder = 'trash' ORDER BY received_at_ms ASC, message_id ASC"
            ),
            None,
        ),
        ThreadTriageAction::SetRead(_) | ThreadTriageAction::SetStarred(_) => {
            if active_folder.is_disposal() {
                (
                    format!(
                        "{base_select}standard_folder = ?3 ORDER BY received_at_ms ASC, message_id ASC"
                    ),
                    Some(active_folder.as_db_str()),
                )
            } else {
                (
                    format!(
                        "{base_select}standard_folder NOT IN ('trash', 'junk', 'drafts') \
                         ORDER BY received_at_ms ASC, message_id ASC"
                    ),
                    None,
                )
            }
        }
    };

    let mut stmt = conn.prepare(&sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok(TriageCandidate {
            message_id: row.get(0)?,
            remote_folder_name: row.get(1)?,
            uidvalidity: row.get(2)?,
            uid: row.get(3)?,
            rfc_message_id: row.get(4)?,
            is_unread: row.get::<_, i64>(5)? != 0,
            is_starred: row.get::<_, i64>(6)? != 0,
        })
    };

    match folder_param {
        Some(folder_db) => stmt
            .query_map(
                params![account_id.as_str(), thread_id.as_str(), folder_db],
                map_row,
            )?
            .collect(),
        None => stmt
            .query_map(params![account_id.as_str(), thread_id.as_str()], map_row)?
            .collect(),
    }
}

fn insert_pending_op(
    conn: &SyncConnection,
    account_id: &AccountId,
    msg: &TriageCandidate,
    op_type: PendingOpType,
    payload: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO pending_ops ( \
            account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            account_id.as_str(),
            msg.message_id,
            msg.remote_folder_name,
            msg.uidvalidity,
            msg.uid,
            msg.rfc_message_id,
            op_type.as_db_str(),
            payload,
            now_ms,
        ],
    )?;
    Ok(())
}
