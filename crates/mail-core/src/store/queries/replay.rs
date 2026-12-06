//! Transactional `pending_ops` replay bookkeeping: FIFO load/count, complete, cancel with
//! folder revert, stale-epoch cancel + detach, prune, and confirmed-move rebinding.

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension, params};

use crate::domain::{AccountId, MessageId, OutboxId, PendingOpType};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::sync::recompute_thread_aggregates_sync;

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

/// Confirmed remote destination of a replayed move (`dest_uid = None` when unresolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedMove {
    pub dest_remote_folder: String,
    pub dest_uidvalidity: u32,
    pub dest_uid: Option<u32>,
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
                   AND expected_uidvalidity IS NOT NULL AND expected_uidvalidity != ?3",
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

    /// Closes a replayed move: deletes the op and rebinds the message row plus every later op
    /// (`op_seq >` current) of that message to the destination coordinates. An unresolved
    /// destination UID leaves the row detached in the destination (`uid = NULL`) for ingest
    /// rebinding, or deletes it (and its remaining ops) when it has no `rfc_message_id`.
    /// Returns a deleted `message_id` for post-commit blob cleanup.
    pub async fn confirm_move(
        &self,
        account_id: &AccountId,
        op_seq: i64,
        dest: ConfirmedMove,
    ) -> Result<Option<MessageId>, CoreError> {
        let acct = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("confirm_move", move |conn| {
            let Some(taken) = take_op_sync(conn, &acct, op_seq)? else {
                return Ok(None);
            };
            let Some(message_id) = taken.message_id else {
                // Offline MoveToTrash followed by ExpungeFromTrash deletes the local row (setting
                // message_id NULL on both ops via ON DELETE SET NULL); rewrite matching later ops
                // so the chained Expunge targets the destination folder/UID.
                if let (Some(src), Some(uv), Some(uid)) = (
                    taken.source_remote_folder,
                    taken.expected_uidvalidity,
                    taken.source_uid,
                ) {
                    conn.execute(
                        "UPDATE pending_ops SET source_remote_folder = ?1, \
                         expected_uidvalidity = ?2, source_uid = ?3 \
                         WHERE account_id = ?4 AND message_id IS NULL \
                           AND source_remote_folder = ?5 AND expected_uidvalidity = ?6 \
                           AND source_uid = ?7 AND op_seq > ?8",
                        params![
                            dest.dest_remote_folder,
                            dest.dest_uidvalidity,
                            dest.dest_uid,
                            acct.as_str(),
                            src,
                            uv,
                            uid,
                            op_seq,
                        ],
                    )?;
                }
                return Ok(None);
            };
            let rfc_message_id: Option<Option<String>> = conn
                .query_row(
                    "SELECT rfc_message_id FROM messages WHERE message_id = ?1",
                    params![message_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(rfc_message_id) = rfc_message_id else {
                return Ok(None);
            };
            if dest.dest_uid.is_none() && rfc_message_id.is_none() {
                return delete_message_and_ops_sync(conn, &message_id, now_ms);
            }
            conn.execute(
                "UPDATE messages SET remote_folder_name = ?1, uidvalidity = ?2, uid = ?3, \
                 updated_at_ms = ?4 WHERE message_id = ?5",
                params![
                    dest.dest_remote_folder,
                    dest.dest_uidvalidity,
                    dest.dest_uid,
                    now_ms,
                    message_id
                ],
            )?;
            conn.execute(
                "UPDATE pending_ops SET source_remote_folder = ?1, expected_uidvalidity = ?2, \
                 source_uid = ?3 WHERE message_id = ?4 AND op_seq > ?5",
                params![
                    dest.dest_remote_folder,
                    dest.dest_uidvalidity,
                    dest.dest_uid,
                    message_id,
                    op_seq
                ],
            )?;
            Ok(None)
        })
        .await
    }
}

struct TakenOp {
    message_id: Option<String>,
    source_remote_folder: Option<String>,
    expected_uidvalidity: Option<u32>,
    source_uid: Option<u32>,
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
                    op_type, payload FROM pending_ops \
             WHERE account_id = ?1 AND op_seq = ?2",
            params![account_id.as_str(), op_seq],
            |row| {
                Ok(TakenOp {
                    message_id: row.get(0)?,
                    source_remote_folder: row.get(1)?,
                    expected_uidvalidity: row.get(2)?,
                    source_uid: row.get(3)?,
                    op_type: row.get(4)?,
                    payload: row.get(5)?,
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
