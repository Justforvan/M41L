//! Durable `outbox_items` persistence: insert, CAS state transitions, local Sent completion,
//! append-to-sent enqueue, and outbox blob reference listing.

use std::collections::HashSet;

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension, params};

use super::drafts::insert_local_draft_row;
use super::replay::{
    collapse_moved_duplicate_sync, load_collapse_row_by_id, load_collapse_row_by_uid, rfc_ids_match,
};
use super::with_read_txn;
use crate::domain::{
    AccountId, AttachmentId, DraftId, LocalDraft, MessageId, OutboxAttachment, OutboxId,
    OutboxItem, OutboxState, ThreadId, canonical_remote_folder_name,
};
use crate::error::CoreError;
use crate::store::fts::{sanitize_fts_body, upsert_message_fts_sync};
use crate::store::sync::recompute_thread_aggregates_sync;
use crate::store::{ConfirmMoveOutcome, SqliteStore};

/// Returns the canonical relative outbox EML path for one item.
pub(crate) fn expected_outbox_eml_path(account_id: &AccountId, outbox_id: &OutboxId) -> String {
    format!(
        "outbox_blobs/{}/{}/sent.eml",
        account_id.as_str(),
        outbox_id.as_str()
    )
}

/// Returns the canonical relative outbox attachment path for one snapshot.
pub(crate) fn expected_outbox_attachment_path(
    account_id: &AccountId,
    outbox_id: &OutboxId,
    attachment_id: &AttachmentId,
) -> String {
    format!(
        "outbox_blobs/{}/{}/{}.bin",
        account_id.as_str(),
        outbox_id.as_str(),
        attachment_id.as_str()
    )
}

/// One copied attachment projected into the local Sent message.
#[derive(Debug, Clone)]
pub struct LocalSentAttachment {
    pub attachment_id: AttachmentId,
    pub blob_uuid: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

/// Post-delivery payload that inserts the local Sent message and closes the outbox row.
#[derive(Debug, Clone)]
pub struct CompleteOutboxSend {
    pub account_id: AccountId,
    pub outbox_id: OutboxId,
    pub thread_id: Option<ThreadId>,
    pub message_id: MessageId,
    pub rfc_message_id: String,
    pub from_name: String,
    pub from_address: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub subject: String,
    pub body_plain: String,
    pub snippet: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub size_bytes: u64,
    pub received_at: String,
    pub received_at_ms: i64,
    pub attachments: Vec<LocalSentAttachment>,
    pub append_to_sent: bool,
}

fn decode_json_string_list(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn encode_json_string_list(values: &[String]) -> String {
    serde_json::to_string(values).unwrap_or_else(|_| String::from("[]"))
}

fn decode_outbox_attachments(
    account_id: &AccountId,
    outbox_id: &OutboxId,
    raw: &str,
) -> Vec<OutboxAttachment> {
    let mut attachments: Vec<OutboxAttachment> = serde_json::from_str(raw).unwrap_or_default();
    attachments.retain(|att| {
        att.blob_path == expected_outbox_attachment_path(account_id, outbox_id, &att.attachment_id)
    });
    attachments
}

fn decode_error_code(raw: Option<String>) -> Option<u16> {
    raw.and_then(|code| code.parse::<u16>().ok())
}

fn decode_outbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxItem> {
    let outbox_raw: String = row.get(0)?;
    let acct_raw: String = row.get(1)?;
    let thread_raw: Option<String> = row.get(2)?;
    let identity_raw: Option<String> = row.get(3)?;
    let state_raw: String = row.get(11)?;
    let error_raw: Option<String> = row.get(12)?;
    let attachments_json: String = row.get(15)?;

    let outbox_id = OutboxId::parse(&outbox_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let account_id = AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let thread_id = match thread_raw {
        Some(raw) => Some(ThreadId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?),
        None => None,
    };
    let sender_identity_id = match identity_raw {
        Some(raw) => Some(
            crate::domain::SenderIdentityId::parse(&raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        ),
        None => None,
    };

    Ok(OutboxItem {
        outbox_id: outbox_id.clone(),
        account_id: account_id.clone(),
        thread_id,
        sender_identity_id,
        from_display_name: row.get(4)?,
        from_email: row.get(5)?,
        rfc_message_id: row.get(6)?,
        subject: row.get(7)?,
        to_addrs: decode_json_string_list(&row.get::<_, String>(8)?),
        cc_addrs: decode_json_string_list(&row.get::<_, String>(9)?),
        bcc_addrs: decode_json_string_list(&row.get::<_, String>(10)?),
        state: OutboxState::from_db_str(&state_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        error_code: decode_error_code(error_raw),
        error_class: row.get(13)?,
        eml_blob_path: row.get(14)?,
        attachments: decode_outbox_attachments(&account_id, &outbox_id, &attachments_json),
        created_at: row.get(16)?,
        created_at_ms: row.get(17)?,
        updated_at: row.get(18)?,
        updated_at_ms: row.get(19)?,
    })
}

fn outbox_select_sql() -> &'static str {
    "SELECT outbox_id, account_id, thread_id, sender_identity_id, from_display_name, \
            from_email, rfc_message_id, subject, to_addrs, cc_addrs, bcc_addrs, state, \
            error_code, error_class, eml_blob_path, attachments_json, created_at, \
            created_at_ms, updated_at, updated_at_ms \
     FROM outbox_items"
}

/// Loads one outbox row by id strictly on `ReadPool`.
pub(crate) fn load_outbox_item_sync(
    conn: &SyncConnection,
    outbox_id: &OutboxId,
) -> rusqlite::Result<Option<OutboxItem>> {
    with_read_txn(conn, |conn| {
        conn.query_row(
            &format!("{} WHERE outbox_id = ?1", outbox_select_sql()),
            params![outbox_id.as_str()],
            decode_outbox_row,
        )
        .optional()
    })
}

/// Lists every non-Sent outbox row oldest first for the boot snapshot and banner.
pub(crate) fn list_unsent_outbox_items_sync(
    conn: &SyncConnection,
) -> rusqlite::Result<Vec<OutboxItem>> {
    let mut stmt = conn.prepare(&format!(
        "{} WHERE state != 'sent' ORDER BY created_at_ms ASC, outbox_id ASC",
        outbox_select_sql()
    ))?;
    stmt.query_map([], decode_outbox_row)?.collect()
}

fn insert_outbox_item_row(conn: &SyncConnection, item: &OutboxItem) -> rusqlite::Result<()> {
    let attachments_json =
        serde_json::to_string(&item.attachments).unwrap_or_else(|_| String::from("[]"));
    conn.execute(
        "INSERT INTO outbox_items ( \
            outbox_id, account_id, thread_id, sender_identity_id, from_display_name, \
            from_email, rfc_message_id, subject, to_addrs, cc_addrs, bcc_addrs, state, \
            error_code, error_class, eml_blob_path, attachments_json, created_at, \
            created_at_ms, updated_at, updated_at_ms \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            item.outbox_id.as_str(),
            item.account_id.as_str(),
            item.thread_id.as_ref().map(ThreadId::as_str),
            item.sender_identity_id
                .as_ref()
                .map(crate::domain::SenderIdentityId::as_str),
            item.from_display_name,
            item.from_email,
            item.rfc_message_id,
            item.subject,
            encode_json_string_list(&item.to_addrs),
            encode_json_string_list(&item.cc_addrs),
            encode_json_string_list(&item.bcc_addrs),
            item.state.as_db_str(),
            item.error_code.map(|code| code.to_string()),
            item.error_class,
            item.eml_blob_path,
            attachments_json,
            item.created_at,
            item.created_at_ms,
            item.updated_at,
            item.updated_at_ms,
        ],
    )?;
    Ok(())
}

impl SqliteStore {
    /// Loads one durable outbox row, or `None` when it no longer exists.
    pub async fn load_outbox_item(
        &self,
        outbox_id: &OutboxId,
    ) -> Result<Option<OutboxItem>, CoreError> {
        let id = outbox_id.clone();
        self.read_pool
            .read("load_outbox_item", move |conn| {
                load_outbox_item_sync(conn, &id)
            })
            .await
    }

    /// Recovers crash-stranded rows in one transaction before the boot snapshot and blob GC:
    /// `pending -> failed` and `sending -> uncertain` with interruption classes.
    pub async fn recover_outbox_states(&self) -> Result<(), CoreError> {
        let now = Timestamp::now();
        self.write_immediate("recover_outbox_states", move |conn| {
            conn.execute(
                "UPDATE outbox_items SET state = 'failed', error_code = NULL, \
                        error_class = 'outbox_interrupted_before_send', updated_at = ?1, \
                        updated_at_ms = ?2 \
                 WHERE state = 'pending'",
                params![now.to_string(), now.as_millisecond()],
            )?;
            conn.execute(
                "UPDATE outbox_items SET state = 'uncertain', error_code = NULL, \
                        error_class = 'outbox_interrupted_during_send', updated_at = ?1, \
                        updated_at_ms = ?2 \
                 WHERE state = 'sending'",
                params![now.to_string(), now.as_millisecond()],
            )?;
            // A provider Sent copy may already prove delivery for a recovered row.
            conn.execute(
                "DELETE FROM outbox_items \
                 WHERE state = 'uncertain' AND TRIM(rfc_message_id) != '' AND EXISTS ( \
                    SELECT 1 FROM messages m \
                    WHERE m.account_id = outbox_items.account_id \
                      AND m.standard_folder = 'sent' \
                      AND m.rfc_message_id IS NOT NULL \
                      AND TRIM(m.rfc_message_id) != '' \
                      AND LOWER(TRIM(m.rfc_message_id)) = LOWER(TRIM(outbox_items.rfc_message_id)) \
                 )",
                [],
            )?;
            Ok(())
        })
        .await
    }

    /// Maps an account's still-`sending` rows to `uncertain` after its worker was stopped and
    /// account removal failed, then deletes `uncertain` rows already proven delivered by a Sent
    /// copy. Returns the reconciled outbox ids so their blobs can be purged.
    pub(crate) async fn recover_stranded_sending_outbox(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<OutboxId>, CoreError> {
        let acct = account_id.clone();
        let now = Timestamp::now();
        self.write_immediate("recover_stranded_sending_outbox", move |conn| {
            conn.execute(
                "UPDATE outbox_items SET state = 'uncertain', error_code = NULL, \
                        error_class = 'outbox_interrupted_during_send', updated_at = ?1, \
                        updated_at_ms = ?2 \
                 WHERE account_id = ?3 AND state = 'sending'",
                params![now.to_string(), now.as_millisecond(), acct.as_str()],
            )?;
            let mut stmt = conn.prepare(
                "SELECT o.outbox_id FROM outbox_items o \
                 WHERE o.account_id = ?1 AND o.state = 'uncertain' \
                   AND TRIM(o.rfc_message_id) != '' AND EXISTS ( \
                    SELECT 1 FROM messages m \
                    WHERE m.account_id = o.account_id AND m.standard_folder = 'sent' \
                      AND m.rfc_message_id IS NOT NULL \
                      AND TRIM(m.rfc_message_id) != '' \
                      AND LOWER(TRIM(m.rfc_message_id)) = LOWER(TRIM(o.rfc_message_id)) \
                 )",
            )?;
            let raw_ids: Vec<String> = stmt
                .query_map(params![acct.as_str()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let mut deleted = Vec::with_capacity(raw_ids.len());
            for raw in raw_ids {
                let outbox_id = OutboxId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
                let changed = conn.execute(
                    "DELETE FROM outbox_items WHERE outbox_id = ?1 AND account_id = ?2",
                    params![outbox_id.as_str(), acct.as_str()],
                )?;
                if changed > 0 {
                    deleted.push(outbox_id);
                }
            }
            Ok(deleted)
        })
        .await
    }

    /// Deletes a `sending`/`uncertain` row when a local Sent copy with the same Message-ID exists.
    pub async fn reconcile_outbox_if_sent(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        self.write_immediate("reconcile_outbox_if_sent", move |conn| {
            let rfc_message_id: Option<String> = conn
                .query_row(
                    "SELECT rfc_message_id FROM outbox_items \
                     WHERE outbox_id = ?1 AND account_id = ?2 \
                       AND state IN ('sending', 'uncertain')",
                    params![id.as_str(), acct.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(rfc_message_id) = rfc_message_id else {
                return Ok(false);
            };
            let trimmed = rfc_message_id.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            let exact_delivered: bool = conn.query_row(
                "SELECT EXISTS( \
                    SELECT 1 FROM messages \
                    WHERE account_id = ?1 AND standard_folder = 'sent' \
                      AND rfc_message_id = ?2 \
                 )",
                params![acct.as_str(), rfc_message_id],
                |row| row.get(0),
            )?;
            let delivered = if exact_delivered {
                true
            } else {
                let norm_rfc = trimmed.to_ascii_lowercase();
                conn.query_row(
                    "SELECT EXISTS( \
                        SELECT 1 FROM messages \
                        WHERE account_id = ?1 AND standard_folder = 'sent' \
                          AND rfc_message_id IS NOT NULL \
                          AND LOWER(TRIM(rfc_message_id)) = ?2 \
                     )",
                    params![acct.as_str(), norm_rfc],
                    |row| row.get(0),
                )?
            };
            if !delivered {
                return Ok(false);
            }
            conn.execute(
                "DELETE FROM outbox_items WHERE outbox_id = ?1",
                params![id.as_str()],
            )?;
            Ok(true)
        })
        .await
    }

    /// Lists the ids of an account's outbox rows that are still `pending`, oldest first.
    pub async fn list_pending_outbox_ids(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<OutboxId>, CoreError> {
        let acct = account_id.clone();
        self.read_pool
            .read("list_pending_outbox_ids", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT outbox_id FROM outbox_items \
                     WHERE account_id = ?1 AND state = 'pending' \
                     ORDER BY created_at_ms ASC, outbox_id ASC",
                )?;
                stmt.query_map(params![acct.as_str()], |row| row.get::<_, String>(0))?
                    .map(|raw| {
                        raw.and_then(|raw| {
                            OutboxId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)
                        })
                    })
                    .collect()
            })
            .await
    }

    /// Inserts a Pending outbox row and deletes its draft in one `BEGIN IMMEDIATE` transaction.
    pub async fn insert_outbox_and_delete_draft(
        &self,
        item: OutboxItem,
        draft_id: DraftId,
    ) -> Result<(), CoreError> {
        self.write_immediate_core("insert_outbox_and_delete_draft", move |conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT account_id FROM local_drafts WHERE draft_id = ?1",
                    params![draft_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("insert_outbox_and_delete_draft", &err))?;
            let Some(existing) = existing else {
                return Err(CoreError::Validation("Draft not found"));
            };
            if existing != item.account_id.as_str() {
                return Err(CoreError::Validation("Draft account mismatch"));
            }
            insert_outbox_item_row(conn, &item)
                .map_err(|err| CoreError::from_rusqlite("insert_outbox_and_delete_draft", &err))?;
            conn.execute(
                "DELETE FROM local_drafts WHERE draft_id = ?1",
                params![draft_id.as_str()],
            )
            .map_err(|err| CoreError::from_rusqlite("insert_outbox_and_delete_draft", &err))?;
            Ok(())
        })
        .await
    }

    /// Atomically transitions `expected -> next` and returns `true` only for the winning CAS.
    pub async fn cas_outbox_state(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        expected: OutboxState,
        next: OutboxState,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        let now = Timestamp::now();
        self.write_immediate("cas_outbox_state", move |conn| {
            let changed = conn.execute(
                "UPDATE outbox_items SET state = ?1, updated_at = ?2, updated_at_ms = ?3 \
                 WHERE outbox_id = ?4 AND account_id = ?5 AND state = ?6",
                params![
                    next.as_db_str(),
                    now.to_string(),
                    now.as_millisecond(),
                    id.as_str(),
                    acct.as_str(),
                    expected.as_db_str(),
                ],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Atomically claims a `failed`/`uncertain` row for an explicit user retry, returning `true`
    /// only for the winning CAS.
    pub async fn retry_outbox_item_cas(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        let now = Timestamp::now();
        self.write_immediate("retry_outbox_item_cas", move |conn| {
            let changed = conn.execute(
                "UPDATE outbox_items SET state = 'sending', updated_at = ?1, updated_at_ms = ?2 \
                 WHERE outbox_id = ?3 AND account_id = ?4 AND state IN ('failed', 'uncertain')",
                params![
                    now.to_string(),
                    now.as_millisecond(),
                    id.as_str(),
                    acct.as_str(),
                ],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Stores the terse failure detail when the item is still `sending`.
    pub async fn fail_outbox_send(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        state: OutboxState,
        error_code: Option<u16>,
        error_class: &'static str,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        let now = Timestamp::now();
        self.write_immediate("fail_outbox_send", move |conn| {
            let changed = conn.execute(
                "UPDATE outbox_items SET state = ?1, error_code = ?2, error_class = ?3, \
                        updated_at = ?4, updated_at_ms = ?5 \
                 WHERE outbox_id = ?6 AND account_id = ?7 AND state = 'sending'",
                params![
                    state.as_db_str(),
                    error_code.map(|code| code.to_string()),
                    error_class,
                    now.to_string(),
                    now.as_millisecond(),
                    id.as_str(),
                    acct.as_str(),
                ],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Deletes one non-Sent outbox row, returning `true` only when a `pending`/`failed`/`uncertain`
    /// row was removed. `sending` and `sent` rows are never discarded.
    pub async fn discard_unsent_outbox_item(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        self.write_immediate("discard_unsent_outbox_item", move |conn| {
            let changed = conn.execute(
                "DELETE FROM outbox_items \
                 WHERE outbox_id = ?1 AND account_id = ?2 \
                   AND state IN ('pending', 'failed', 'uncertain')",
                params![id.as_str(), acct.as_str()],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Inserts a fresh Composer draft and deletes the `failed`/`uncertain` outbox row in one
    /// transaction. Returns `false` (rolling back the draft) when the row is no longer editable.
    pub async fn edit_outbox_to_draft(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        draft: LocalDraft,
    ) -> Result<bool, CoreError> {
        let acct = account_id.clone();
        let id = outbox_id.clone();
        self.write_immediate_core("edit_outbox_to_draft", move |conn| {
            if draft.account_id != acct {
                return Err(CoreError::Validation("Draft account mismatch"));
            }
            let changed = conn
                .execute(
                    "DELETE FROM outbox_items \
                     WHERE outbox_id = ?1 AND account_id = ?2 \
                       AND state IN ('failed', 'uncertain')",
                    params![id.as_str(), acct.as_str()],
                )
                .map_err(|err| CoreError::from_rusqlite("edit_outbox_to_draft", &err))?;
            if changed == 0 {
                return Ok(false);
            }
            insert_local_draft_row(conn, &draft)
                .map_err(|err| CoreError::from_rusqlite("edit_outbox_to_draft", &err))?;
            Ok(true)
        })
        .await
    }

    /// Deletes one outbox row (used by tests and completion bookkeeping).
    pub async fn delete_outbox_item(&self, outbox_id: &OutboxId) -> Result<(), CoreError> {
        let id = outbox_id.clone();
        self.write_immediate("delete_outbox_item", move |conn| {
            conn.execute(
                "DELETE FROM outbox_items WHERE outbox_id = ?1",
                params![id.as_str()],
            )?;
            Ok(())
        })
        .await
    }

    /// Lists every `(account_id, outbox_id)` directory referenced by live outbox rows or pending
    /// `append_to_sent` ops for startup orphan GC.
    pub async fn list_referenced_outbox_blobs(
        &self,
    ) -> Result<HashSet<(String, String)>, CoreError> {
        self.read_pool
            .read("list_referenced_outbox_blobs", |conn| {
                let mut stmt = conn.prepare(
                    "SELECT account_id, outbox_id FROM outbox_items \
                     UNION \
                     SELECT account_id, outbox_id FROM pending_ops \
                     WHERE op_type = 'append_to_sent' AND outbox_id IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// Inserts the local Sent message, deletes the outbox row, and optionally enqueues one
    /// durable `append_to_sent` op in one transaction. Returns `false` when a synced Sent copy
    /// already exists and the local row is not inserted.
    pub async fn complete_outbox_send(&self, done: CompleteOutboxSend) -> Result<bool, CoreError> {
        self.write_immediate_core("complete_outbox_send", move |conn| {
            let state: Option<String> = conn
                .query_row(
                    "SELECT state FROM outbox_items WHERE outbox_id = ?1 AND account_id = ?2",
                    params![done.outbox_id.as_str(), done.account_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;
            let Some(state) = state else {
                return Err(CoreError::Validation("Outbox item not found"));
            };
            if state != OutboxState::Sending.as_db_str() {
                return Err(CoreError::Runtime {
                    op: "complete_outbox_send",
                    reason: "outbox_not_sending",
                });
            }

            // Sync can ingest the provider-saved Sent copy before this completion commits.
            let trimmed_rfc = done.rfc_message_id.trim();
            let existing_remote_sent: Option<String> = if trimmed_rfc.is_empty() {
                None
            } else {
                let exact: Option<String> = conn
                    .query_row(
                        "SELECT message_id FROM messages \
                         WHERE account_id = ?1 AND standard_folder = 'sent' \
                           AND rfc_message_id = ?2 \
                         ORDER BY message_id ASC LIMIT 1",
                        params![done.account_id.as_str(), done.rfc_message_id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;
                match exact {
                    Some(id) => Some(id),
                    None => {
                        let norm_rfc = trimmed_rfc.to_ascii_lowercase();
                        conn.query_row(
                            "SELECT message_id FROM messages \
                             WHERE account_id = ?1 AND standard_folder = 'sent' \
                               AND rfc_message_id IS NOT NULL \
                               AND LOWER(TRIM(rfc_message_id)) = ?2 \
                             ORDER BY message_id ASC LIMIT 1",
                            params![done.account_id.as_str(), norm_rfc],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?
                    }
                }
            };
            if existing_remote_sent.is_some() {
                conn.execute(
                    "DELETE FROM outbox_items WHERE outbox_id = ?1",
                    params![done.outbox_id.as_str()],
                )
                .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;
                return Ok(false);
            }

            let now = Timestamp::now();
            let now_ms = now.as_millisecond();
            let thread_id = resolve_local_sent_thread(
                conn,
                &done.account_id,
                done.thread_id.as_ref(),
                &done.subject,
                &done.snippet,
                now_ms,
            )
            .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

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
                    ?1, ?2, ?3, 'sent', \
                    NULL, NULL, NULL, \
                    ?4, ?5, ?6, \
                    ?7, ?8, ?9, ?10, \
                    NULL, NULL, ?11, ?12, \
                    ?13, ?14, ?15, \
                    0, 0, ?16, \
                    'Cached', NULL, ?17, ?17 \
                 )",
                params![
                    done.message_id.as_str(),
                    done.account_id.as_str(),
                    thread_id.as_str(),
                    done.rfc_message_id,
                    done.in_reply_to,
                    encode_json_string_list(&done.references),
                    done.from_name,
                    done.from_address,
                    encode_json_string_list(&done.to_addrs),
                    encode_json_string_list(&done.cc_addrs),
                    done.subject,
                    done.snippet,
                    done.received_at,
                    done.received_at_ms,
                    done.size_bytes as i64,
                    i64::from(!done.attachments.is_empty()),
                    now_ms,
                ],
            )
            .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

            conn.execute(
                "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                 VALUES (?1, NULL, ?2, ?3)",
                params![done.message_id.as_str(), done.body_plain, now_ms],
            )
            .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

            let fts_body = sanitize_fts_body(Some(done.body_plain.as_str()), None);
            upsert_message_fts_sync(
                conn,
                done.message_id.as_str(),
                &done.from_name,
                &done.from_address,
                &done.subject,
                &fts_body,
            )
            .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

            for att in &done.attachments {
                conn.execute(
                    "INSERT INTO attachments ( \
                        attachment_id, account_id, message_id, content_id, \
                        filename, mime_type, size_bytes, is_inline, \
                        blob_uuid, blob_state, imap_section \
                     ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, 0, ?7, 'Cached', NULL)",
                    params![
                        att.attachment_id.as_str(),
                        done.account_id.as_str(),
                        done.message_id.as_str(),
                        att.filename,
                        att.mime_type,
                        att.size_bytes as i64,
                        att.blob_uuid,
                    ],
                )
                .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;
            }

            recompute_thread_aggregates_sync(conn, thread_id.as_str(), now_ms)
                .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

            conn.execute(
                "DELETE FROM outbox_items WHERE outbox_id = ?1",
                params![done.outbox_id.as_str()],
            )
            .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;

            if done.append_to_sent {
                conn.execute(
                    "INSERT INTO pending_ops ( \
                        account_id, message_id, source_remote_folder, expected_uidvalidity, \
                        source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms \
                     ) VALUES (?1, ?2, NULL, NULL, NULL, ?3, ?4, 'append_to_sent', '', ?5)",
                    params![
                        done.account_id.as_str(),
                        done.message_id.as_str(),
                        done.rfc_message_id,
                        done.outbox_id.as_str(),
                        now_ms,
                    ],
                )
                .map_err(|err| CoreError::from_rusqlite("complete_outbox_send", &err))?;
            }

            Ok(true)
        })
        .await
    }

    /// Deletes a completed `append_to_sent` op and binds the local Sent row to remote coordinates,
    /// collapsing into an already-bound same-`rfc_message_id` Sent row when present and rebinding
    /// any non-`append_to_sent` `NULL`-coord pending ops.
    pub async fn complete_append_to_sent(
        &self,
        account_id: &AccountId,
        op_seq: i64,
        dest_remote_folder: String,
        dest_uidvalidity: Option<u32>,
        dest_uid: Option<u32>,
        existing_dest_uid: Option<u32>,
    ) -> Result<ConfirmMoveOutcome, CoreError> {
        let acct = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("complete_append_to_sent", move |conn| {
            let dest_remote_folder = canonical_remote_folder_name(&dest_remote_folder);
            let op_row: Option<Option<String>> = conn
                .query_row(
                    "SELECT message_id FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
                    params![acct.as_str(), op_seq],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(message_id) = op_row else {
                return Ok(ConfirmMoveOutcome {
                    resolved: false,
                    pruned: None,
                    rebound_earlier_ops: false,
                    merged_thread: None,
                });
            };
            conn.execute(
                "DELETE FROM pending_ops WHERE account_id = ?1 AND op_seq = ?2",
                params![acct.as_str(), op_seq],
            )?;
            let (Some(message_id), Some(dest_uidvalidity)) = (message_id, dest_uidvalidity) else {
                return Ok(ConfirmMoveOutcome {
                    resolved: false,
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

            if let Some(uid) = dest_uid.or(existing_dest_uid) {
                match load_collapse_row_by_uid(
                    conn,
                    &acct,
                    &dest_remote_folder,
                    dest_uidvalidity,
                    uid,
                )? {
                    None if dest_uid.is_some() => {
                        conn.execute(
                            "UPDATE messages \
                             SET remote_folder_name = ?1, uidvalidity = ?2, uid = ?3, \
                                 updated_at_ms = ?4 \
                             WHERE message_id = ?5",
                            params![
                                dest_remote_folder,
                                dest_uidvalidity,
                                uid,
                                now_ms,
                                m1.message_id,
                            ],
                        )?;
                        let rebound_earlier_ops = rebind_local_sent_null_ops_sync(
                            conn,
                            &acct,
                            op_seq,
                            &m1.message_id,
                            &dest_remote_folder,
                            dest_uidvalidity,
                            uid,
                        )?;
                        return Ok(ConfirmMoveOutcome {
                            resolved: true,
                            pruned: None,
                            rebound_earlier_ops,
                            merged_thread: None,
                        });
                    }
                    Some(m2) if m2.message_id == m1.message_id => {
                        conn.execute(
                            "UPDATE messages SET updated_at_ms = ?1 WHERE message_id = ?2",
                            params![now_ms, m1.message_id],
                        )?;
                        let rebound_earlier_ops = rebind_local_sent_null_ops_sync(
                            conn,
                            &acct,
                            op_seq,
                            &m1.message_id,
                            &dest_remote_folder,
                            dest_uidvalidity,
                            uid,
                        )?;
                        return Ok(ConfirmMoveOutcome {
                            resolved: true,
                            pruned: None,
                            rebound_earlier_ops,
                            merged_thread: None,
                        });
                    }
                    Some(m2)
                        if m1
                            .rfc_message_id
                            .as_deref()
                            .zip(m2.rfc_message_id.as_deref())
                            .is_some_and(|(a, b)| rfc_ids_match(a, b)) =>
                    {
                        return collapse_moved_duplicate_sync(
                            conn,
                            &acct,
                            op_seq,
                            &m1,
                            &m2,
                            &dest_remote_folder,
                            dest_uidvalidity,
                            uid,
                            now_ms,
                            false,
                        );
                    }
                    None | Some(_) => {
                        // Missing `existing_dest_uid` row or UID occupied by a different message:
                        // detach `m1` below rather than raising a UNIQUE conflict.
                    }
                }
            }

            // Never overwrite or detach a row that is already bound to a valid remote UID.
            conn.execute(
                "UPDATE messages \
                 SET remote_folder_name = ?1, uidvalidity = ?2, uid = NULL, updated_at_ms = ?3 \
                 WHERE message_id = ?4 AND uid IS NULL",
                params![dest_remote_folder, dest_uidvalidity, now_ms, m1.message_id],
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
}

fn rebind_local_sent_null_ops_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    current_op_seq: i64,
    message_id: &str,
    dest_remote_folder: &str,
    dest_uidvalidity: u32,
    dest_uid: u32,
) -> rusqlite::Result<bool> {
    let rebound_earlier = conn
        .query_row(
            "SELECT 1 FROM pending_ops \
             WHERE account_id = ?1 AND message_id = ?2 AND op_seq < ?3 \
               AND op_type != 'append_to_sent' AND source_uid IS NULL \
               AND (source_remote_folder IS NULL OR source_remote_folder = ?4) \
             LIMIT 1",
            params![
                account_id.as_str(),
                message_id,
                current_op_seq,
                dest_remote_folder
            ],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    conn.execute(
        "UPDATE pending_ops \
         SET source_remote_folder = ?1, expected_uidvalidity = ?2, source_uid = ?3 \
         WHERE account_id = ?4 AND message_id = ?5 AND op_seq != ?6 \
           AND op_type != 'append_to_sent' AND source_uid IS NULL \
           AND (source_remote_folder IS NULL OR source_remote_folder = ?1)",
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

/// Resolves an existing thread for the local Sent row or inserts a fresh one.
fn resolve_local_sent_thread(
    conn: &SyncConnection,
    account_id: &AccountId,
    requested: Option<&ThreadId>,
    subject: &str,
    snippet: &str,
    now_ms: i64,
) -> rusqlite::Result<ThreadId> {
    if let Some(thread_id) = requested {
        let owner: Option<String> = conn
            .query_row(
                "SELECT account_id FROM threads WHERE thread_id = ?1",
                params![thread_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() == Some(account_id.as_str()) {
            return Ok(thread_id.clone());
        }
    }

    let thread_id = ThreadId::new_v7();
    conn.execute(
        "INSERT INTO threads ( \
            thread_id, account_id, subject, snippet, \
            latest_message_at, latest_message_at_ms, \
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, ?7, ?7)",
        params![
            thread_id.as_str(),
            account_id.as_str(),
            subject,
            snippet,
            Timestamp::from_millisecond(now_ms)
                .unwrap_or_else(|_| Timestamp::now())
                .to_string(),
            now_ms,
            now_ms,
        ],
    )?;
    Ok(thread_id)
}
