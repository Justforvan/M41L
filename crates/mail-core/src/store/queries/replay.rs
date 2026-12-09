//! Transactional `pending_ops` replay bookkeeping: FIFO load/count, complete, cancel with
//! folder revert, stale-epoch cancel + detach, prune, and confirmed-move rebinding.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension, params};

use crate::domain::{
    AccountId, MessageId, OutboxId, PendingOpType, StandardFolder, ThreadId,
    canonical_remote_folder_name,
};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::sync::{ThreadMergeRecord, recompute_thread_aggregates_sync};

/// One durable `pending_ops` row loaded for replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOpRecord {
    pub op_seq: i64,
    pub message_id: Option<MessageId>,
    pub source_remote_folder: Option<String>,
    pub expected_uidvalidity: Option<u32>,
    pub source_uid: Option<u32>,
    pub rfc_message_id: Option<String>,
    /// Set for `append_to_sent` ops; locates `outbox_blobs/<account>/<outbox_id>/sent.eml`.
    pub outbox_id: Option<OutboxId>,
    pub op_type: PendingOpType,
    pub payload: String,
}

/// Confirmed remote destination of a replayed move (`dest_uid = None` when unresolved or already bound).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedMove {
    pub dest_remote_folder: String,
    pub dest_uidvalidity: u32,
    pub dest_uid: Option<u32>,
    pub existing_dest_uid: Option<u32>,
    pub prune_if_unmatched: bool,
}

/// Outcome of `SqliteStore::confirm_move` and `SqliteStore::complete_append_to_sent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmMoveOutcome {
    /// True when the moved message was bound to a concrete destination UID or collapsed into one.
    pub resolved: bool,
    /// Deleted message id (either a collapsed duplicate loser or a pruned row) for blob cleanup.
    pub pruned: Option<MessageId>,
    /// True when an op with `op_seq < current` was retargeted onto concrete destination coordinates.
    pub rebound_earlier_ops: bool,
    /// Populated when a cross-thread collapse merged two distinct threads.
    pub merged_thread: Option<ThreadMergeRecord>,
}

impl SqliteStore {
    /// Loads up to `limit` ops of `account_id` with `op_seq > after_op_seq` in ascending order.
    pub async fn load_pending_ops(
        &self,
        account_id: &AccountId,
        after_op_seq: i64,
        limit: usize,
    ) -> Result<Vec<PendingOpRecord>, CoreError> {
        let acct = account_id.clone();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read_pool
            .read("load_pending_ops", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT op_seq, message_id, source_remote_folder, expected_uidvalidity, \
                            source_uid, rfc_message_id, outbox_id, op_type, payload \
                     FROM pending_ops WHERE account_id = ?1 AND op_seq > ?2 \
                     ORDER BY op_seq ASC LIMIT ?3",
                )?;
                stmt.query_map(params![acct.as_str(), after_op_seq, limit], |row| {
                    let message_id: Option<String> = row.get(1)?;
                    let outbox_id: Option<String> = row.get(6)?;
                    let op_type: String = row.get(7)?;
                    Ok(PendingOpRecord {
                        op_seq: row.get(0)?,
                        message_id: message_id.and_then(|raw| MessageId::parse(&raw).ok()),
                        source_remote_folder: row.get(2)?,
                        expected_uidvalidity: row.get(3)?,
                        source_uid: row.get(4)?,
                        rfc_message_id: row.get(5)?,
                        outbox_id: outbox_id.and_then(|raw| OutboxId::parse(&raw).ok()),
                        op_type: PendingOpType::from_db_str(&op_type)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        payload: row.get(8)?,
                    })
                })?
                .collect()
            })
            .await
    }

    /// Returns the real `COUNT(*)` of queued `pending_ops` for `account_id`.
    pub async fn count_pending_ops(&self, account_id: &AccountId) -> Result<u64, CoreError> {
        let acct = account_id.clone();
        self.read_pool
            .read("count_pending_ops", move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1",
                    params![acct.as_str()],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .map(|n| u64::try_from(n).unwrap_or(0))
    }

    /// Deletes a successfully replayed op.
    pub async fn complete_pending_op(
        &self,
        account_id: &AccountId,
        op_seq: i64,
    ) -> Result<(), CoreError> {
        let acct = account_id.clone();
        self.write_immediate("complete_pending_op", move |conn| {
            conn.execute(
                "DELETE FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
                params![acct.as_str(), op_seq],
            )?;
            Ok(())
        })
        .await
    }

    /// Cancels an op whose remote mutation never happened. Move ops revert the local
    /// `standard_folder` to the folder mapped to `source_remote_folder` (server truth).
    /// Returns `true` when a local message row changed.
    pub async fn cancel_pending_op_reverting_folder(
        &self,
        account_id: &AccountId,
        op_seq: i64,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("cancel_pending_op", move |conn| {
            let Some(taken) = take_op_sync(conn, &acct, op_seq)? else {
                return Ok(false);
            };
            let (Ok(op_type), Some(message_id)) =
                (PendingOpType::from_db_str(&taken.op_type), taken.message_id)
            else {
                return Ok(false);
            };
            let thread_id: Option<String> = conn
                .query_row(
                    "SELECT thread_id FROM messages WHERE message_id = ?1",
                    params![message_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(thread_id) = thread_id else {
                return Ok(false);
            };

            match op_type {
                PendingOpType::Archive | PendingOpType::MoveToTrash | PendingOpType::MarkNotJunk => {
                    let Some(source) = taken.source_remote_folder else {
                        return Ok(false);
                    };
                    let has_later_move = conn
                        .query_row(
                            "SELECT 1 FROM pending_ops \
                             WHERE account_id = ?1 AND message_id = ?2 AND op_seq > ?3 \
                               AND op_type IN ('archive', 'move_to_trash', 'mark_not_junk') \
                             LIMIT 1",
                            params![acct.as_str(), message_id, op_seq],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    if has_later_move {
                        return Ok(false);
                    }
                    let revert_to: Option<String> = conn
                        .query_row(
                            "SELECT standard_folder FROM folder_mappings \
                             WHERE account_id = ?1 AND remote_folder_name = ?2",
                            params![acct.as_str(), source],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let Some(revert_to) = revert_to else {
                        return Ok(false);
                    };
                    conn.execute(
                        "UPDATE messages SET standard_folder = ?1, updated_at_ms = ?2 WHERE message_id = ?3",
                        params![revert_to, now_ms, message_id],
                    )?;
                }
                PendingOpType::SetRead | PendingOpType::SetStarred => {
                    let has_later_same = conn
                        .query_row(
                            "SELECT 1 FROM pending_ops \
                             WHERE account_id = ?1 AND message_id = ?2 AND op_seq > ?3 \
                               AND op_type = ?4 \
                             LIMIT 1",
                            params![acct.as_str(), message_id, op_seq, taken.op_type],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    if has_later_same {
                        return Ok(false);
                    }
                    if op_type == PendingOpType::SetRead {
                        let revert_unread = i64::from(taken.payload == "true");
                        conn.execute(
                            "UPDATE messages SET is_unread = ?1, updated_at_ms = ?2 WHERE message_id = ?3",
                            params![revert_unread, now_ms, message_id],
                        )?;
                    } else {
                        let revert_starred = i64::from(taken.payload != "true");
                        conn.execute(
                            "UPDATE messages SET is_starred = ?1, updated_at_ms = ?2 WHERE message_id = ?3",
                            params![revert_starred, now_ms, message_id],
                        )?;
                    }
                }
                PendingOpType::Expunge => return Ok(false),
                PendingOpType::AppendToSent => return Ok(false),
            }

            recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
            Ok(true)
        })
        .await
    }

    /// Cancels every op of `account_id` targeting `remote_folder` under a `UIDVALIDITY` other than
    /// `server_uidvalidity`, detaching their local messages (`uid`/`uidvalidity = NULL`, keeping
    /// `message_id`, `thread_id`, and blobs) so ingest rebinds them by `rfc_message_id`.
    /// Returns the number of cancelled ops.
    pub async fn cancel_stale_epoch_ops(
        &self,
        account_id: &AccountId,
        remote_folder: &str,
        server_uidvalidity: u32,
    ) -> Result<usize, CoreError> {
        let acct = account_id.clone();
        let folder = remote_folder.to_owned();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("cancel_stale_epoch_ops", move |conn| {
            conn.execute(
                "UPDATE messages SET uid = NULL, uidvalidity = NULL, updated_at_ms = ?1 \
                 WHERE account_id = ?2 AND remote_folder_name = ?3 \
                   AND (uidvalidity IS NULL OR uidvalidity != ?4) \
                   AND message_id IN ( \
                       SELECT message_id FROM pending_ops \
                       WHERE account_id = ?2 AND source_remote_folder = ?3 \
                         AND expected_uidvalidity IS NOT NULL AND expected_uidvalidity != ?4 \
                         AND message_id IS NOT NULL)",
                params![now_ms, acct.as_str(), folder, server_uidvalidity],
            )?;
            let cancelled = conn.execute(
                "DELETE FROM pending_ops \
                 WHERE account_id = ?1 AND source_remote_folder = ?2 \
                   AND expected_uidvalidity IS NOT NULL AND expected_uidvalidity != ?3 \
                   AND source_uid IS NOT NULL",
                params![acct.as_str(), folder, server_uidvalidity],
            )?;
            Ok(cancelled)
        })
        .await
    }

    /// Deletes the op, its message row (if any), and every other op of that message, then
    /// recomputes/prunes the thread. Returns the deleted `message_id` for post-commit blob cleanup.
    pub async fn prune_message_for_op(
        &self,
        account_id: &AccountId,
        op_seq: i64,
    ) -> Result<Option<MessageId>, CoreError> {
        let acct = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("prune_message_for_op", move |conn| {
            let Some(TakenOp {
                message_id: Some(message_id),
                ..
            }) = take_op_sync(conn, &acct, op_seq)?
            else {
                return Ok(None);
            };
            delete_message_and_ops_sync(conn, &message_id, now_ms)
        })
        .await
    }

    /// Closes a replayed move: deletes the op and rebinds the message row plus its queued ops
    /// to the destination coordinates, or collapses a moved row into an already-bound same-
    /// `rfc_message_id` destination row (e.g. Gmail `[Gmail]/All Mail`). An unresolved destination
    /// UID leaves the row detached (`uid = NULL`) for ingest rebinding, or prunes it when
    /// `prune_if_unmatched` is set or it has no `rfc_message_id`.
    pub async fn confirm_move(
        &self,
        account_id: &AccountId,
        op_seq: i64,
        dest: ConfirmedMove,
    ) -> Result<ConfirmMoveOutcome, CoreError> {
        let acct = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("confirm_move", move |conn| {
            let dest_remote_folder = canonical_remote_folder_name(&dest.dest_remote_folder);
            let Some(taken) = take_op_sync(conn, &acct, op_seq)? else {
                return Ok(ConfirmMoveOutcome {
                    resolved: false,
                    pruned: None,
                    rebound_earlier_ops: false,
                    merged_thread: None,
                });
            };
            let Some(message_id) = taken.message_id else {
                // Offline MoveToTrash followed by ExpungeFromTrash deletes the local row (setting
                // message_id NULL on both ops via ON DELETE SET NULL); rewrite matching later ops
                // so the chained Expunge targets the destination folder/UID.
                let (Some(src), Some(uv), Some(uid)) = (
                    taken.source_remote_folder,
                    taken.expected_uidvalidity,
                    taken.source_uid,
                ) else {
                    return Ok(ConfirmMoveOutcome {
                        resolved: false,
                        pruned: None,
                        rebound_earlier_ops: false,
                        merged_thread: None,
                    });
                };

                let (resolved_uid, resolved, dedup_against_dest) =
                    if let Some(dest_uid) = dest.dest_uid {
                        (Some(dest_uid), true, false)
                    } else if let Some(existing_uid) = dest.existing_dest_uid {
                        let dest_rfc: Option<Option<String>> = conn
                            .query_row(
                                "SELECT rfc_message_id FROM messages \
                                 WHERE account_id = ?1 AND remote_folder_name = ?2 \
                                   AND uidvalidity = ?3 AND uid = ?4",
                                params![
                                    acct.as_str(),
                                    dest_remote_folder,
                                    dest.dest_uidvalidity,
                                    existing_uid
                                ],
                                |row| row.get(0),
                            )
                            .optional()?;
                        let matched = dest_rfc
                            .flatten()
                            .as_deref()
                            .zip(taken.rfc_message_id.as_deref())
                            .is_some_and(|(a, b)| rfc_ids_match(a, b));
                        if matched {
                            (Some(existing_uid), true, true)
                        } else {
                            (None, false, false)
                        }
                    } else {
                        (None, false, false)
                    };

                if dedup_against_dest && let Some(target_uid) = resolved_uid {
                    if (src.as_str(), uv, uid)
                        != (dest_remote_folder.as_str(), dest.dest_uidvalidity, target_uid)
                    {
                        let mut existing_dest_ops: HashSet<(String, String)> = {
                            let mut stmt = conn.prepare(
                                "SELECT op_type, payload FROM pending_ops \
                                 WHERE account_id = ?1 AND message_id IS NULL \
                                   AND source_remote_folder = ?2 AND expected_uidvalidity = ?3 \
                                   AND source_uid = ?4 AND op_seq != ?5 AND op_type != 'append_to_sent'",
                            )?;
                            stmt.query_map(
                                params![
                                    acct.as_str(),
                                    dest_remote_folder,
                                    dest.dest_uidvalidity,
                                    target_uid,
                                    op_seq
                                ],
                                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                            )?
                            .collect::<rusqlite::Result<_>>()?
                        };
                        let chained: Vec<(i64, String, String)> = {
                            let mut stmt = conn.prepare(
                                "SELECT op_seq, op_type, payload FROM pending_ops \
                                 WHERE account_id = ?1 AND message_id IS NULL \
                                   AND source_remote_folder = ?2 AND expected_uidvalidity = ?3 \
                                   AND source_uid = ?4 AND op_seq > ?5 AND op_type != 'append_to_sent' \
                                 ORDER BY op_seq ASC",
                            )?;
                            stmt.query_map(
                                params![acct.as_str(), src, uv, uid, op_seq],
                                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                            )?
                            .collect::<rusqlite::Result<_>>()?
                        };
                        for (chained_seq, op_type, payload) in chained {
                            if !existing_dest_ops.insert((op_type, payload)) {
                                conn.execute(
                                    "DELETE FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
                                    params![acct.as_str(), chained_seq],
                                )?;
                            } else {
                                conn.execute(
                                    "UPDATE pending_ops SET source_remote_folder = ?1, \
                                     expected_uidvalidity = ?2, source_uid = ?3 \
                                     WHERE account_id = ?4 AND op_seq = ?5",
                                    params![
                                        dest_remote_folder,
                                        dest.dest_uidvalidity,
                                        target_uid,
                                        acct.as_str(),
                                        chained_seq,
                                    ],
                                )?;
                            }
                        }
                    }
                } else {
                    let rfc_lower = if resolved_uid.is_none() {
                        taken
                            .rfc_message_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .map(str::to_ascii_lowercase)
                    } else {
                        None
                    };
                    let rewrites_expunge = if rfc_lower.is_some() {
                        conn.query_row(
                            "SELECT 1 FROM pending_ops \
                             WHERE account_id = ?1 AND message_id IS NULL \
                               AND source_remote_folder = ?2 AND expected_uidvalidity = ?3 \
                               AND source_uid = ?4 AND op_seq > ?5 AND op_type = 'expunge' \
                             LIMIT 1",
                            params![acct.as_str(), src, uv, uid, op_seq],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some()
                    } else {
                        false
                    };
                    conn.execute(
                        "UPDATE pending_ops SET source_remote_folder = ?1, \
                         expected_uidvalidity = ?2, source_uid = ?3 \
                         WHERE account_id = ?4 AND message_id IS NULL \
                           AND source_remote_folder = ?5 AND expected_uidvalidity = ?6 \
                           AND source_uid = ?7 AND op_seq > ?8 AND op_type != 'append_to_sent'",
                        params![
                            dest_remote_folder,
                            dest.dest_uidvalidity,
                            resolved_uid,
                            acct.as_str(),
                            src,
                            uv,
                            uid,
                            op_seq,
                        ],
                    )?;
                    if rewrites_expunge
                        && let Some(rfc_lower) = rfc_lower
                        && let Some(mapped_trash) = conn
                            .query_row(
                                "SELECT remote_folder_name FROM folder_mappings \
                                 WHERE account_id = ?1 AND standard_folder = 'trash'",
                                params![acct.as_str()],
                                |row| row.get::<_, String>(0),
                            )
                            .optional()?
                        && canonical_remote_folder_name(&mapped_trash) == dest_remote_folder
                    {
                        conn.execute(
                            "INSERT INTO expunge_tombstones ( \
                                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
                             ) VALUES (?1, 'trash', ?2, ?3) \
                             ON CONFLICT(account_id, standard_folder, rfc_message_id_lower) \
                             DO UPDATE SET created_at_ms = excluded.created_at_ms",
                            params![acct.as_str(), rfc_lower, now_ms],
                        )?;
                    }
                }

                return Ok(ConfirmMoveOutcome {
                    resolved,
                    pruned: None,
                    rebound_earlier_ops: false,
                    merged_thread: None,
                });
            };

            let Some(m1) = load_collapse_row_by_id(conn, &acct, &message_id)? else {
                return Ok(ConfirmMoveOutcome {
                    resolved: false,
                    pruned: None,
                    rebound_earlier_ops: false,
                    merged_thread: None,
                });
            };

            if let Some(dest_uid) = dest.dest_uid {
                let rebound_earlier_ops = rebind_message_and_ops_sync(
                    conn,
                    &acct,
                    op_seq,
                    &m1.message_id,
                    &dest_remote_folder,
                    dest.dest_uidvalidity,
                    Some(dest_uid),
                    now_ms,
                )?;
                return Ok(ConfirmMoveOutcome {
                    resolved: true,
                    pruned: None,
                    rebound_earlier_ops,
                    merged_thread: None,
                });
            }

            if let Some(existing_uid) = dest.existing_dest_uid
                && let Some(m2) = load_collapse_row_by_uid(
                    conn,
                    &acct,
                    &dest_remote_folder,
                    dest.dest_uidvalidity,
                    existing_uid,
                )?
            {
                if m2.message_id == m1.message_id {
                    let rebound_earlier_ops = rebind_message_and_ops_sync(
                        conn,
                        &acct,
                        op_seq,
                        &m1.message_id,
                        &dest_remote_folder,
                        dest.dest_uidvalidity,
                        Some(existing_uid),
                        now_ms,
                    )?;
                    return Ok(ConfirmMoveOutcome {
                        resolved: true,
                        pruned: None,
                        rebound_earlier_ops,
                        merged_thread: None,
                    });
                }
                if m1
                    .rfc_message_id
                    .as_deref()
                    .zip(m2.rfc_message_id.as_deref())
                    .is_some_and(|(a, b)| rfc_ids_match(a, b))
                {
                    return collapse_moved_duplicate_sync(
                        conn,
                        &acct,
                        op_seq,
                        &m1,
                        &m2,
                        &dest_remote_folder,
                        dest.dest_uidvalidity,
                        existing_uid,
                        now_ms,
                        true,
                    );
                }
            }

            // Unresolved or mismatched destination: prune if requested (`!exists`) or un-rebindable.
            let has_rfc_id = m1
                .rfc_message_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if dest.prune_if_unmatched || !has_rfc_id {
                let pruned = delete_message_and_ops_sync(conn, &m1.message_id, now_ms)?;
                return Ok(ConfirmMoveOutcome {
                    resolved: false,
                    pruned,
                    rebound_earlier_ops: false,
                    merged_thread: None,
                });
            }

            rebind_message_and_ops_sync(
                conn,
                &acct,
                op_seq,
                &m1.message_id,
                &dest_remote_folder,
                dest.dest_uidvalidity,
                None,
                now_ms,
            )?;
            Ok(ConfirmMoveOutcome {
                resolved: false,
                pruned: None,
                rebound_earlier_ops: false,
                merged_thread: None,
            })
        })
        .await
    }

    /// Binds orphaned (`message_id IS NULL`, `source_uid IS NULL`) `move_to_trash`/`expunge` ops
    /// for `(account_id, LOWER(TRIM(rfc_message_id)))` in `remote_folder` to concrete coordinates,
    /// returning `(canonical_folder, rebound_earlier)` where `rebound_earlier` is true if any bound
    /// op had `op_seq < current_op_seq`. `Some(Sent)` also binds `source_remote_folder IS NULL`
    /// and clears the `'sent'` tombstone; `Some(Trash)` clears the `'trash'` tombstone; `None`
    /// leaves `expunge_tombstones` untouched.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn bind_orphaned_expunge_ops(
        &self,
        account_id: &AccountId,
        current_op_seq: i64,
        remote_folder: &str,
        uidvalidity: u32,
        uid: u32,
        rfc_message_id: &str,
        tombstone_folder: Option<StandardFolder>,
    ) -> Result<(String, bool), CoreError> {
        let acct = account_id.clone();
        let canonical_folder = canonical_remote_folder_name(remote_folder);
        let rfc_lower = rfc_message_id.trim().to_ascii_lowercase();
        self.write_immediate("bind_orphaned_expunge_ops", move |conn| {
            let folder_predicate = if tombstone_folder == Some(StandardFolder::Sent) {
                "(source_remote_folder IS NULL OR source_remote_folder = ?1 \
                 OR (?1 = 'INBOX' AND LOWER(source_remote_folder) = 'inbox'))"
            } else {
                "(source_remote_folder = ?1 \
                 OR (?1 = 'INBOX' AND LOWER(source_remote_folder) = 'inbox'))"
            };
            let check_earlier_sql = format!(
                "SELECT 1 FROM pending_ops \
                 WHERE account_id = ?2 \
                   AND op_seq < ?3 \
                   AND message_id IS NULL \
                   AND source_uid IS NULL \
                   AND {folder_predicate} \
                   AND op_type IN ('move_to_trash', 'expunge') \
                   AND LOWER(TRIM(rfc_message_id)) = ?4 \
                 LIMIT 1"
            );
            let rebound_earlier = conn
                .query_row(
                    &check_earlier_sql,
                    params![canonical_folder, acct.as_str(), current_op_seq, rfc_lower],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            let update_sql = format!(
                "UPDATE pending_ops \
                 SET source_remote_folder = ?1, expected_uidvalidity = ?2, source_uid = ?3 \
                 WHERE account_id = ?4 \
                   AND message_id IS NULL \
                   AND source_uid IS NULL \
                   AND {folder_predicate} \
                   AND op_type IN ('move_to_trash', 'expunge') \
                   AND LOWER(TRIM(rfc_message_id)) = ?5"
            );
            conn.execute(
                &update_sql,
                params![canonical_folder, uidvalidity, uid, acct.as_str(), rfc_lower],
            )?;
            if let Some(std_folder) = tombstone_folder
                .filter(|f| matches!(f, StandardFolder::Sent | StandardFolder::Trash))
            {
                conn.execute(
                    "DELETE FROM expunge_tombstones \
                     WHERE account_id = ?1 AND standard_folder = ?2 \
                       AND rfc_message_id_lower = ?3",
                    params![acct.as_str(), std_folder.as_db_str(), rfc_lower],
                )?;
            }
            Ok((canonical_folder, rebound_earlier))
        })
        .await
    }
}

pub(super) struct CollapseRow {
    pub(super) message_id: String,
    pub(super) thread_id: String,
    pub(super) standard_folder: String,
    pub(super) rfc_message_id: Option<String>,
    pub(super) body_state: String,
    pub(super) is_unread: i64,
    pub(super) is_starred: i64,
}

pub(super) fn rfc_ids_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

fn decode_collapse_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CollapseRow> {
    Ok(CollapseRow {
        message_id: row.get(0)?,
        thread_id: row.get(1)?,
        standard_folder: row.get(2)?,
        rfc_message_id: row.get(3)?,
        body_state: row.get(4)?,
        is_unread: row.get(5)?,
        is_starred: row.get(6)?,
    })
}

pub(super) fn load_collapse_row_by_id(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &str,
) -> rusqlite::Result<Option<CollapseRow>> {
    conn.query_row(
        "SELECT message_id, thread_id, standard_folder, rfc_message_id, body_state, \
                is_unread, is_starred \
         FROM messages WHERE account_id = ?1 AND message_id = ?2",
        params![account_id.as_str(), message_id],
        decode_collapse_row,
    )
    .optional()
}

pub(super) fn load_collapse_row_by_uid(
    conn: &SyncConnection,
    account_id: &AccountId,
    remote_folder_name: &str,
    uidvalidity: u32,
    uid: u32,
) -> rusqlite::Result<Option<CollapseRow>> {
    conn.query_row(
        "SELECT message_id, thread_id, standard_folder, rfc_message_id, body_state, \
                is_unread, is_starred \
         FROM messages \
         WHERE account_id = ?1 AND remote_folder_name = ?2 \
           AND uidvalidity = ?3 AND uid = ?4",
        params![account_id.as_str(), remote_folder_name, uidvalidity, uid],
        decode_collapse_row,
    )
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn rebind_message_and_ops_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    current_op_seq: i64,
    message_id: &str,
    dest_remote_folder: &str,
    dest_uidvalidity: u32,
    dest_uid: Option<u32>,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE messages SET remote_folder_name = ?1, uidvalidity = ?2, uid = ?3, \
         updated_at_ms = ?4 WHERE message_id = ?5",
        params![
            dest_remote_folder,
            dest_uidvalidity,
            dest_uid,
            now_ms,
            message_id
        ],
    )?;
    // Delete superseded earlier move ops so rewinding never replays an older move out of order.
    conn.execute(
        "DELETE FROM pending_ops \
         WHERE account_id = ?1 AND message_id = ?2 AND op_seq < ?3 \
           AND op_type IN ('archive', 'move_to_trash', 'mark_not_junk')",
        params![account_id.as_str(), message_id, current_op_seq],
    )?;
    let rebound_earlier = if dest_uid.is_some() {
        conn.query_row(
            "SELECT 1 FROM pending_ops \
             WHERE account_id = ?1 AND message_id = ?2 \
               AND op_seq < ?3 AND op_type != 'append_to_sent' \
             LIMIT 1",
            params![account_id.as_str(), message_id, current_op_seq],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    } else {
        false
    };
    conn.execute(
        "UPDATE pending_ops SET source_remote_folder = ?1, expected_uidvalidity = ?2, \
         source_uid = ?3 \
         WHERE account_id = ?4 AND message_id = ?5 \
           AND op_seq != ?6 AND op_type != 'append_to_sent'",
        params![
            dest_remote_folder,
            dest_uidvalidity,
            dest_uid,
            account_id.as_str(),
            message_id,
            current_op_seq,
        ],
    )?;
    Ok(rebound_earlier)
}

fn count_cached_non_inline_attachments(
    conn: &SyncConnection,
    account_id: &AccountId,
    message_id: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM attachments \
         WHERE account_id = ?1 AND message_id = ?2 \
           AND is_inline = 0 AND blob_state = 'Cached'",
        params![account_id.as_str(), message_id],
        |row| row.get(0),
    )
}

#[derive(Default)]
struct RetargetSummary {
    latest_is_unread: Option<i64>,
    latest_is_starred: Option<i64>,
    latest_move_folder: Option<&'static str>,
    rebound_earlier_ops: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collapse_moved_duplicate_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    current_op_seq: i64,
    m1: &CollapseRow,
    m2: &CollapseRow,
    dest_remote_folder: &str,
    dest_uidvalidity: u32,
    existing_uid: u32,
    now_ms: i64,
    supersede_earlier_moves: bool,
) -> rusqlite::Result<ConfirmMoveOutcome> {
    let keep_m1 = match (m1.body_state.as_str(), m2.body_state.as_str()) {
        ("Cached", "HeadersOnly") => true,
        ("HeadersOnly", "Cached") => false,
        _ => {
            let m1_atts = count_cached_non_inline_attachments(conn, account_id, &m1.message_id)?;
            let m2_atts = count_cached_non_inline_attachments(conn, account_id, &m2.message_id)?;
            m1_atts > m2_atts
        }
    };
    let (keeper, loser) = if keep_m1 { (m1, m2) } else { (m2, m1) };

    if supersede_earlier_moves {
        // Delete superseded earlier move ops across both rows so they never invert move order
        // or overwrite `latest_move_folder`.
        conn.execute(
            "DELETE FROM pending_ops \
             WHERE account_id = ?1 AND message_id IN (?2, ?3) AND op_seq < ?4 \
               AND op_type IN ('archive', 'move_to_trash', 'mark_not_junk')",
            params![
                account_id.as_str(),
                m1.message_id,
                m2.message_id,
                current_op_seq
            ],
        )?;
    }

    // Load all remaining non-append_to_sent ops across both rows in FIFO order.
    let ops: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT op_seq, op_type, payload FROM pending_ops \
             WHERE account_id = ?1 AND message_id IN (?2, ?3) \
               AND op_seq != ?4 AND op_type != 'append_to_sent' \
             ORDER BY op_seq ASC",
        )?;
        stmt.query_map(
            params![
                account_id.as_str(),
                m1.message_id,
                m2.message_id,
                current_op_seq
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .collect::<rusqlite::Result<_>>()?
    };

    // Keep only the latest op per `op_type` across the collapsed pair.
    let mut last_index_by_type: HashMap<&str, usize> = HashMap::new();
    for (idx, (_, op_type, _)) in ops.iter().enumerate() {
        last_index_by_type.insert(op_type.as_str(), idx);
    }

    let mut summary = RetargetSummary::default();
    for (idx, (seq, op_type, payload)) in ops.iter().enumerate() {
        if last_index_by_type.get(op_type.as_str()) != Some(&idx) {
            conn.execute(
                "DELETE FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
                params![account_id.as_str(), seq],
            )?;
            continue;
        }
        conn.execute(
            "UPDATE pending_ops \
             SET message_id = ?1, source_remote_folder = ?2, \
                 expected_uidvalidity = ?3, source_uid = ?4 \
             WHERE account_id = ?5 AND op_seq = ?6",
            params![
                keeper.message_id,
                dest_remote_folder,
                dest_uidvalidity,
                existing_uid,
                account_id.as_str(),
                seq,
            ],
        )?;
        if *seq < current_op_seq {
            summary.rebound_earlier_ops = true;
        }
        match op_type.as_str() {
            "set_read" => {
                summary.latest_is_unread = Some(i64::from(payload != "true"));
            }
            "set_starred" => {
                summary.latest_is_starred = Some(i64::from(payload == "true"));
            }
            "archive" => {
                summary.latest_move_folder = Some("archive");
            }
            "move_to_trash" => {
                summary.latest_move_folder = Some("trash");
            }
            "mark_not_junk" => {
                summary.latest_move_folder = Some("inbox");
            }
            _ => {}
        }
    }

    // Delete `loser` before updating `keeper` so `idx_messages_remote_uid` stays unique when `keeper == m1`.
    conn.execute(
        "DELETE FROM messages WHERE message_id = ?1",
        params![loser.message_id],
    )?;

    let final_folder = summary
        .latest_move_folder
        .unwrap_or(m2.standard_folder.as_str());
    let final_is_unread = summary.latest_is_unread.unwrap_or(m2.is_unread);
    let final_is_starred = summary.latest_is_starred.unwrap_or(m2.is_starred);
    conn.execute(
        "UPDATE messages \
         SET remote_folder_name = ?1, uidvalidity = ?2, uid = ?3, \
             standard_folder = ?4, is_unread = ?5, is_starred = ?6, updated_at_ms = ?7 \
         WHERE message_id = ?8",
        params![
            dest_remote_folder,
            dest_uidvalidity,
            existing_uid,
            final_folder,
            final_is_unread,
            final_is_starred,
            now_ms,
            keeper.message_id,
        ],
    )?;

    let mut merged_thread = None;
    let surviving_tid: &str = if loser.thread_id != keeper.thread_id {
        let loser_remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            params![loser.thread_id],
            |row| row.get(0),
        )?;
        let keeper_remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            params![keeper.thread_id],
            |row| row.get(0),
        )?;
        let (surviving, absorbed) = if loser_remaining == 0 {
            (keeper.thread_id.as_str(), loser.thread_id.as_str())
        } else if keeper_remaining == 1 {
            (loser.thread_id.as_str(), keeper.thread_id.as_str())
        } else if keeper.thread_id <= loser.thread_id {
            (keeper.thread_id.as_str(), loser.thread_id.as_str())
        } else {
            (loser.thread_id.as_str(), keeper.thread_id.as_str())
        };

        conn.execute(
            "UPDATE messages SET thread_id = ?1, updated_at_ms = ?2 \
             WHERE thread_id = ?3 AND account_id = ?4",
            params![surviving, now_ms, absorbed, account_id.as_str()],
        )?;

        let quick_replies: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT draft_id, updated_at_ms FROM local_drafts \
                 WHERE account_id = ?1 AND thread_id IN (?2, ?3) \
                   AND draft_kind = 'QuickReply' \
                 ORDER BY updated_at_ms ASC, draft_id ASC",
            )?;
            stmt.query_map(params![account_id.as_str(), surviving, absorbed], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        if quick_replies.len() > 1 {
            for (draft_id, _) in &quick_replies[..quick_replies.len() - 1] {
                conn.execute(
                    "UPDATE local_drafts SET draft_kind = 'Composer' WHERE draft_id = ?1",
                    params![draft_id],
                )?;
            }
        }
        conn.execute(
            "UPDATE local_drafts SET thread_id = ?1 \
             WHERE thread_id = ?2 AND account_id = ?3",
            params![surviving, absorbed, account_id.as_str()],
        )?;
        conn.execute(
            "UPDATE outbox_items SET thread_id = ?1 \
             WHERE thread_id = ?2 AND account_id = ?3",
            params![surviving, absorbed, account_id.as_str()],
        )?;
        recompute_thread_aggregates_sync(conn, absorbed, now_ms)?;
        if let (Ok(surviving_thread_id), Ok(absorbed_tid)) =
            (ThreadId::parse(surviving), ThreadId::parse(absorbed))
        {
            merged_thread = Some(ThreadMergeRecord {
                account_id: account_id.clone(),
                surviving_thread_id,
                merged_thread_ids: vec![absorbed_tid],
            });
        }
        surviving
    } else {
        keeper.thread_id.as_str()
    };
    recompute_thread_aggregates_sync(conn, surviving_tid, now_ms)?;

    Ok(ConfirmMoveOutcome {
        resolved: true,
        pruned: MessageId::parse(&loser.message_id).ok(),
        rebound_earlier_ops: summary.rebound_earlier_ops,
        merged_thread,
    })
}

struct TakenOp {
    message_id: Option<String>,
    source_remote_folder: Option<String>,
    expected_uidvalidity: Option<u32>,
    source_uid: Option<u32>,
    rfc_message_id: Option<String>,
    op_type: String,
    payload: String,
}

/// Deletes op `op_seq` of `account_id`, returning its message, source coordinates, type, and payload.
fn take_op_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    op_seq: i64,
) -> rusqlite::Result<Option<TakenOp>> {
    let row = conn
        .query_row(
            "SELECT message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                    rfc_message_id, op_type, payload FROM pending_ops \
             WHERE account_id = ?1 AND op_seq = ?2",
            params![account_id.as_str(), op_seq],
            |row| {
                Ok(TakenOp {
                    message_id: row.get(0)?,
                    source_remote_folder: row.get(1)?,
                    expected_uidvalidity: row.get(2)?,
                    source_uid: row.get(3)?,
                    rfc_message_id: row.get(4)?,
                    op_type: row.get(5)?,
                    payload: row.get(6)?,
                })
            },
        )
        .optional()?;
    if row.is_some() {
        conn.execute(
            "DELETE FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
            params![account_id.as_str(), op_seq],
        )?;
    }
    Ok(row)
}

fn delete_message_and_ops_sync(
    conn: &SyncConnection,
    message_id: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<MessageId>> {
    conn.execute(
        "DELETE FROM pending_ops WHERE message_id = ?1",
        params![message_id],
    )?;
    let thread_id: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE message_id = ?1",
            params![message_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(thread_id) = thread_id else {
        return Ok(None);
    };
    conn.execute(
        "DELETE FROM messages WHERE message_id = ?1",
        params![message_id],
    )?;
    recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
    Ok(MessageId::parse(message_id).ok())
}
