//! Local draft tables, seed-source loading, and attachment record persistence.

use std::collections::HashSet;

use jiff::Timestamp;
use rusqlite::types::Value;
use rusqlite::{Connection as SyncConnection, OptionalExtension, params, params_from_iter};

use super::with_read_txn;
use crate::domain::{
    AccountId, AttachmentId, DraftAttachment, DraftId, DraftKind, DraftListPage, DraftListQuery,
    DraftSummary, LocalDraft, MailboxScope, MessageBodyState, MessageId, SaveDraftRequest,
    SenderIdentityId, StandardFolder, ThreadId,
};
use crate::error::CoreError;
use crate::store::SqliteStore;

/// One message inspected while seeding a local draft.
#[derive(Debug, Clone)]
pub(crate) struct DraftSeedSource {
    pub message_id: MessageId,
    pub standard_folder: StandardFolder,
    pub from_name: String,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub delivered_to: Option<String>,
    pub reply_to: Option<String>,
    pub rfc_message_id: Option<String>,
    pub references: Vec<String>,
    pub subject: String,
    pub received_at: String,
    pub body_state: MessageBodyState,
    pub has_uid: bool,
    pub body_plain: String,
}

/// Returns the canonical relative draft blob path for one attachment.
pub(crate) fn expected_draft_blob_path(
    account_id: &AccountId,
    draft_id: &DraftId,
    attachment_id: &AttachmentId,
) -> String {
    format!(
        "draft_blobs/{}/{}/{}.bin",
        account_id.as_str(),
        draft_id.as_str(),
        attachment_id.as_str()
    )
}

fn decode_attachments_json(raw: &str) -> Vec<DraftAttachment> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn decode_local_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LocalDraft> {
    let draft_raw: String = row.get(0)?;
    let acct_raw: String = row.get(1)?;
    let thread_raw: Option<String> = row.get(2)?;
    let kind_raw: String = row.get(3)?;
    let identity_raw: Option<String> = row.get(4)?;
    let to_json: String = row.get(5)?;
    let cc_json: String = row.get(6)?;
    let bcc_json: String = row.get(7)?;
    let attachments_json: String = row.get(12)?;

    let draft_id = DraftId::parse(&draft_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let account_id = AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let thread_id = match thread_raw {
        Some(raw) => Some(ThreadId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?),
        None => None,
    };
    let sender_identity_id = match identity_raw {
        Some(raw) => {
            Some(SenderIdentityId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?)
        }
        None => None,
    };

    let mut attachments = decode_attachments_json(&attachments_json);
    attachments.retain(|att| {
        att.blob_path == expected_draft_blob_path(&account_id, &draft_id, &att.attachment_id)
    });
    for att in &mut attachments {
        att.blob_available = false;
    }

    Ok(LocalDraft {
        draft_id,
        account_id,
        thread_id,
        draft_kind: DraftKind::from_db_str(&kind_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        sender_identity_id,
        to_addrs: decode_json_string_list(&to_json),
        cc_addrs: decode_json_string_list(&cc_json),
        bcc_addrs: decode_json_string_list(&bcc_json),
        subject: row.get(8)?,
        body_text: row.get(9)?,
        in_reply_to: row.get(10)?,
        references_header: row.get(11)?,
        attachments,
        updated_at: row.get(13)?,
        updated_at_ms: row.get(14)?,
    })
}

fn decode_json_string_list(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn encode_json_string_list(values: &[String]) -> String {
    serde_json::to_string(values).unwrap_or_else(|_| String::from("[]"))
}

/// Loads one local draft by id strictly on `ReadPool`.
pub(crate) fn load_local_draft_sync(
    conn: &SyncConnection,
    draft_id: &DraftId,
) -> rusqlite::Result<Option<LocalDraft>> {
    with_read_txn(conn, |conn| load_local_draft_inner(conn, draft_id))
}

fn load_local_draft_inner(
    conn: &SyncConnection,
    draft_id: &DraftId,
) -> rusqlite::Result<Option<LocalDraft>> {
    conn.query_row(
        "SELECT draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
                to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
                references_header, attachments_json, updated_at, updated_at_ms \
         FROM local_drafts WHERE draft_id = ?1",
        params![draft_id.as_str()],
        decode_local_draft_row,
    )
    .optional()
}

/// Loads the single QuickReply draft belonging to `(account, thread)`, if any.
pub(crate) fn load_quick_reply_for_thread_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<LocalDraft>> {
    with_read_txn(conn, |conn| {
        load_quick_reply_inner(conn, account_id, thread_id)
    })
}

fn load_quick_reply_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<LocalDraft>> {
    conn.query_row(
        "SELECT draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
                to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
                references_header, attachments_json, updated_at, updated_at_ms \
         FROM local_drafts \
         WHERE account_id = ?1 AND thread_id = ?2 AND draft_kind = 'QuickReply'",
        params![account_id.as_str(), thread_id.as_str()],
        decode_local_draft_row,
    )
    .optional()
}

pub(super) fn insert_local_draft_row(
    conn: &SyncConnection,
    draft: &LocalDraft,
) -> rusqlite::Result<()> {
    let attachments_json =
        serde_json::to_string(&draft.attachments).unwrap_or_else(|_| String::from("[]"));
    conn.execute(
        "INSERT INTO local_drafts ( \
            draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
            to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
            references_header, attachments_json, updated_at, updated_at_ms \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            draft.draft_id.as_str(),
            draft.account_id.as_str(),
            draft.thread_id.as_ref().map(ThreadId::as_str),
            draft.draft_kind.as_db_str(),
            draft
                .sender_identity_id
                .as_ref()
                .map(SenderIdentityId::as_str),
            encode_json_string_list(&draft.to_addrs),
            encode_json_string_list(&draft.cc_addrs),
            encode_json_string_list(&draft.bcc_addrs),
            draft.subject,
            draft.body_text,
            draft.in_reply_to,
            draft.references_header,
            attachments_json,
            draft.updated_at,
            draft.updated_at_ms,
        ],
    )?;
    Ok(())
}

/// Queries a virtualized local Drafts page strictly on `ReadPool`.
pub(crate) fn query_draft_list_page_sync(
    conn: &SyncConnection,
    query: &DraftListQuery,
) -> rusqlite::Result<DraftListPage> {
    with_read_txn(conn, |conn| query_draft_list_page_inner(conn, query))
}

fn query_draft_list_page_inner(
    conn: &SyncConnection,
    query: &DraftListQuery,
) -> rusqlite::Result<DraftListPage> {
    let mut bind_params = Vec::new();
    let scope_clause = match &query.scope {
        MailboxScope::AllMailboxes => String::new(),
        MailboxScope::Account(account_id) => {
            bind_params.push(Value::Text(account_id.as_str().to_owned()));
            String::from(" WHERE d.account_id = ?1")
        }
    };

    let count_sql = format!("SELECT COUNT(*) FROM local_drafts d{scope_clause}");
    let total_raw: i64 =
        conn.query_row(&count_sql, params_from_iter(bind_params.iter()), |row| {
            row.get(0)
        })?;
    let total_count = u64::try_from(total_raw).unwrap_or(0);

    if total_count == 0 || query.limit == 0 {
        return Ok(DraftListPage {
            total_count,
            offset: 0,
            rows: Vec::new(),
        });
    }

    let effective_offset = if query.offset >= total_count {
        total_count.saturating_sub(query.limit)
    } else {
        query.offset
    };

    let mut page_params = bind_params;
    let limit_i64 = i64::try_from(query.limit).unwrap_or(i64::MAX);
    let offset_i64 = i64::try_from(effective_offset).unwrap_or(0);
    page_params.push(Value::Integer(limit_i64));
    page_params.push(Value::Integer(offset_i64));
    let (p_limit, p_offset) = if scope_clause.is_empty() {
        ("?1", "?2")
    } else {
        ("?2", "?3")
    };

    let page_sql = format!(
        "SELECT d.draft_id, d.account_id, a.display_name, d.thread_id, d.draft_kind, \
                d.subject, d.to_addrs, d.attachments_json, d.updated_at, d.updated_at_ms, \
                (SELECT m.standard_folder FROM messages m \
                 WHERE m.thread_id = d.thread_id \
                 ORDER BY CASE WHEN m.standard_folder NOT IN ('trash', 'junk') THEN 0 ELSE 1 END ASC, \
                          m.received_at_ms DESC, \
                          CASE m.standard_folder \
                              WHEN 'inbox' THEN 0 \
                              WHEN 'sent' THEN 1 \
                              WHEN 'archive' THEN 2 \
                              WHEN 'drafts' THEN 3 \
                              WHEN 'trash' THEN 4 \
                              WHEN 'junk' THEN 5 \
                              ELSE 6 \
                          END ASC, \
                          m.message_id DESC LIMIT 1) \
         FROM local_drafts d \
         JOIN accounts a ON a.account_id = d.account_id{scope_clause} \
         ORDER BY d.updated_at_ms DESC, d.draft_id DESC \
         LIMIT {p_limit} OFFSET {p_offset}"
    );

    let mut stmt = conn.prepare(&page_sql)?;
    let rows = stmt
        .query_map(params_from_iter(page_params.iter()), |row| {
            let draft_raw: String = row.get(0)?;
            let acct_raw: String = row.get(1)?;
            let thread_raw: Option<String> = row.get(3)?;
            let kind_raw: String = row.get(4)?;
            let to_json: String = row.get(6)?;
            let attachments_json: String = row.get(7)?;
            let thread_folder_raw: Option<String> = row.get(10)?;
            let thread_folder = match thread_folder_raw {
                Some(raw) => Some(
                    StandardFolder::from_db_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
                ),
                None => None,
            };
            let attachments = decode_attachments_json(&attachments_json);
            Ok(DraftSummary {
                draft_id: DraftId::parse(&draft_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
                account_id: AccountId::parse(&acct_raw)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                account_display_name: row.get(2)?,
                thread_id: match thread_raw {
                    Some(raw) => {
                        Some(ThreadId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?)
                    }
                    None => None,
                },
                thread_folder,
                draft_kind: DraftKind::from_db_str(&kind_raw)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                subject: row.get(5)?,
                to_addrs: decode_json_string_list(&to_json),
                has_attachments: !attachments.is_empty(),
                updated_at: row.get(8)?,
                updated_at_ms: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(DraftListPage {
        total_count,
        offset: effective_offset,
        rows,
    })
}

/// Lists all `(account_id, draft_id, attachment_id)` tuples referenced by `local_drafts`.
/// Returns `None` when any row carries malformed `attachments_json` so GC can stay conservative.
pub(crate) fn list_referenced_draft_blobs_sync(
    conn: &SyncConnection,
) -> rusqlite::Result<Option<HashSet<(String, String, String)>>> {
    let mut stmt =
        conn.prepare("SELECT account_id, draft_id, attachments_json FROM local_drafts")?;
    let mut out = HashSet::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let account: String = row.get(0)?;
        let draft: String = row.get(1)?;
        let json: String = row.get(2)?;
        let Ok(attachments) = serde_json::from_str::<Vec<DraftAttachment>>(&json) else {
            return Ok(None);
        };
        for att in attachments {
            out.insert((
                account.clone(),
                draft.clone(),
                att.attachment_id.as_str().to_owned(),
            ));
        }
    }
    Ok(Some(out))
}

/// Loads every message in a thread with the headers and cached body needed for draft seeding.
pub(crate) fn load_thread_messages_for_draft_seed_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<DraftSeedSource>> {
    with_read_txn(conn, |conn| {
        let mut stmt = conn.prepare(
            "SELECT m.message_id, m.standard_folder, m.from_name, m.from_address, \
                    m.to_json, m.cc_json, m.delivered_to, m.reply_to, m.rfc_message_id, \
                    m.references_json, m.subject, m.received_at, mb.raw_plain, mb.raw_html, \
                    m.snippet, m.body_state, (m.uid IS NOT NULL) \
             FROM messages m \
             LEFT JOIN message_bodies mb ON mb.message_id = m.message_id \
             WHERE m.account_id = ?1 AND m.thread_id = ?2 \
             ORDER BY m.received_at_ms DESC, m.message_id DESC",
        )?;
        stmt.query_map(params![account_id.as_str(), thread_id.as_str()], |row| {
            let mid_raw: String = row.get(0)?;
            let folder_raw: String = row.get(1)?;
            let to_json: String = row.get(4)?;
            let cc_json: String = row.get(5)?;
            let refs_json: String = row.get(9)?;
            let raw_plain: Option<String> = row.get(12)?;
            let raw_html: Option<String> = row.get(13)?;
            let snippet: String = row.get(14)?;
            let body_state_raw: String = row.get(15)?;
            let has_uid: bool = row.get::<_, i64>(16)? != 0;
            let body_state = MessageBodyState::from_db_str(&body_state_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let body_plain =
                crate::store::resolve_display_body_plain(raw_plain.as_deref(), raw_html.as_deref());
            Ok(DraftSeedSource {
                message_id: MessageId::parse(&mid_raw)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                standard_folder: StandardFolder::from_db_str(&folder_raw)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                from_name: row.get(2)?,
                from_address: row.get(3)?,
                to_addresses: decode_json_string_list(&to_json),
                cc_addresses: decode_json_string_list(&cc_json),
                delivered_to: row.get(6)?,
                reply_to: row.get(7)?,
                rfc_message_id: row.get(8)?,
                references: decode_json_string_list(&refs_json),
                subject: row.get(10)?,
                received_at: row.get(11)?,
                body_state,
                has_uid,
                body_plain: if body_plain.trim().is_empty() {
                    snippet
                } else {
                    body_plain
                },
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}

/// Loads the account that owns a thread, or `None` when the thread is absent.
pub(crate) fn load_thread_account_sync(
    conn: &SyncConnection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<AccountId>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT account_id FROM threads WHERE thread_id = ?1",
            params![thread_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|value| AccountId::parse(&value).ok()))
}

impl SqliteStore {
    /// Lists all draft attachment references for startup orphan GC.
    pub async fn list_referenced_draft_blobs(
        &self,
    ) -> Result<Option<HashSet<(String, String, String)>>, CoreError> {
        self.read_pool
            .read(
                "list_referenced_draft_blobs",
                list_referenced_draft_blobs_sync,
            )
            .await
    }

    /// Inserts a new local draft row inside one `BEGIN IMMEDIATE` transaction.
    pub async fn insert_local_draft(&self, draft: LocalDraft) -> Result<(), CoreError> {
        self.write_immediate_core("insert_local_draft", move |conn| {
            insert_local_draft_row(conn, &draft)
                .map_err(|err| CoreError::from_rusqlite("insert_local_draft", &err))
        })
        .await
    }

    /// Inserts a QuickReply unless `(account, thread)` already owns one, then returns the winner.
    pub async fn get_or_create_local_quick_reply_draft(
        &self,
        draft: LocalDraft,
    ) -> Result<LocalDraft, CoreError> {
        self.write_immediate_core("get_or_create_local_quick_reply_draft", move |conn| {
            let Some(thread_id) = draft.thread_id.as_ref() else {
                return Err(CoreError::Validation("Quick reply requires a thread"));
            };
            if let Some(existing) = load_quick_reply_inner(conn, &draft.account_id, thread_id)
                .map_err(|err| {
                    CoreError::from_rusqlite("get_or_create_local_quick_reply_draft", &err)
                })?
            {
                return Ok(existing);
            }
            if let Err(err) = insert_local_draft_row(conn, &draft) {
                // A concurrent writer may have won the partial unique index. Return its row.
                if let Some(existing) = load_quick_reply_inner(conn, &draft.account_id, thread_id)
                    .map_err(|load_err| {
                    CoreError::from_rusqlite("get_or_create_local_quick_reply_draft", &load_err)
                })? {
                    return Ok(existing);
                }
                return Err(CoreError::from_rusqlite(
                    "get_or_create_local_quick_reply_draft",
                    &err,
                ));
            }
            Ok(draft)
        })
        .await
    }

    /// Atomically promotes a QuickReply to Composer, returning the row unchanged when already Composer.
    pub async fn promote_quick_reply_to_composer(
        &self,
        draft_id: &DraftId,
    ) -> Result<LocalDraft, CoreError> {
        let id = draft_id.clone();
        self.write_immediate_core("promote_quick_reply_to_composer", move |conn| {
            let existing = load_local_draft_inner(conn, &id)
                .map_err(|err| CoreError::from_rusqlite("promote_quick_reply_to_composer", &err))?
                .ok_or(CoreError::Validation("Draft not found"))?;
            if existing.draft_kind == DraftKind::QuickReply {
                let now = Timestamp::now();
                conn.execute(
                    "UPDATE local_drafts SET draft_kind = 'Composer', updated_at = ?1, \
                            updated_at_ms = ?2 WHERE draft_id = ?3",
                    params![now.to_string(), now.as_millisecond(), id.as_str()],
                )
                .map_err(|err| CoreError::from_rusqlite("promote_quick_reply_to_composer", &err))?;
            }
            load_local_draft_inner(conn, &id)
                .map_err(|err| CoreError::from_rusqlite("promote_quick_reply_to_composer", &err))?
                .ok_or(CoreError::Validation("Draft not found"))
        })
        .await
    }

    /// Lists local drafts for the Drafts folder strictly on the read-only pool.
    pub async fn list_drafts(&self, query: DraftListQuery) -> Result<DraftListPage, CoreError> {
        self.read_pool
            .read("list_drafts", move |conn| {
                query_draft_list_page_sync(conn, &query)
            })
            .await
    }

    /// Idempotently updates mutable draft fields and returns the saved row, rejecting account mismatch.
    pub async fn save_local_draft(&self, req: SaveDraftRequest) -> Result<LocalDraft, CoreError> {
        self.write_immediate_core("save_local_draft", move |conn| {
            let existing_account: Option<String> = conn
                .query_row(
                    "SELECT account_id FROM local_drafts WHERE draft_id = ?1",
                    params![req.draft_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("save_local_draft", &err))?;
            let Some(existing_account) = existing_account else {
                return Err(CoreError::Validation("Draft not found"));
            };
            if existing_account != req.account_id.as_str() {
                return Err(CoreError::Validation("Draft account mismatch"));
            }

            let identity = match req.sender_identity_id.as_ref() {
                Some(id) => match conn
                    .query_row(
                        "SELECT identity_id FROM sender_identities \
                         WHERE identity_id = ?1 AND account_id = ?2",
                        params![id.as_str(), req.account_id.as_str()],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|err| CoreError::from_rusqlite("save_local_draft", &err))?
                {
                    Some(identity_id) => Some(identity_id),
                    None => {
                        return Err(CoreError::Validation("Sender identity not found"));
                    }
                },
                None => None,
            };

            let now = Timestamp::now();
            conn.execute(
                "UPDATE local_drafts SET \
                    sender_identity_id = ?1, to_addrs = ?2, cc_addrs = ?3, bcc_addrs = ?4, \
                    subject = ?5, body_text = ?6, updated_at = ?7, updated_at_ms = ?8 \
                 WHERE draft_id = ?9 AND account_id = ?10",
                params![
                    identity,
                    encode_json_string_list(&req.to_addrs),
                    encode_json_string_list(&req.cc_addrs),
                    encode_json_string_list(&req.bcc_addrs),
                    req.subject,
                    req.body_text,
                    now.to_string(),
                    now.as_millisecond(),
                    req.draft_id.as_str(),
                    req.account_id.as_str(),
                ],
            )
            .map_err(|err| CoreError::from_rusqlite("save_local_draft", &err))?;

            conn.query_row(
                "SELECT draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
                        to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
                        references_header, attachments_json, updated_at, updated_at_ms \
                 FROM local_drafts WHERE draft_id = ?1",
                params![req.draft_id.as_str()],
                decode_local_draft_row,
            )
            .map_err(|err| CoreError::from_rusqlite("save_local_draft", &err))
        })
        .await
    }

    /// Deletes a draft and returns its owning account for post-commit blob purge (idempotent).
    pub async fn delete_local_draft(
        &self,
        draft_id: &DraftId,
    ) -> Result<Option<AccountId>, CoreError> {
        let id = draft_id.clone();
        self.write_immediate_core("delete_local_draft", move |conn| {
            let account: Option<String> = conn
                .query_row(
                    "SELECT account_id FROM local_drafts WHERE draft_id = ?1",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("delete_local_draft", &err))?;
            let Some(account) = account else {
                return Ok(None);
            };
            conn.execute(
                "DELETE FROM local_drafts WHERE draft_id = ?1",
                params![id.as_str()],
            )
            .map_err(|err| CoreError::from_rusqlite("delete_local_draft", &err))?;
            Ok(AccountId::parse(&account).ok())
        })
        .await
    }

    /// Appends one attachment record, rejecting duplicates and account mismatch.
    pub async fn append_local_draft_attachment(
        &self,
        draft_id: &DraftId,
        account_id: &AccountId,
        attachment: DraftAttachment,
    ) -> Result<LocalDraft, CoreError> {
        let id = draft_id.clone();
        let acct = account_id.clone();
        let att = attachment.clone();
        self.write_immediate_core("append_local_draft_attachment", move |conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT account_id, attachments_json FROM local_drafts WHERE draft_id = ?1",
                    params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("append_local_draft_attachment", &err))?;
            let Some((existing_account, attachments_json)) = row else {
                return Err(CoreError::Validation("Draft not found"));
            };
            if existing_account != acct.as_str() {
                return Err(CoreError::Validation("Draft account mismatch"));
            }
            let mut attachments = decode_attachments_json(&attachments_json);
            if !attachments
                .iter()
                .any(|existing| existing.attachment_id == att.attachment_id)
            {
                attachments.push(att);
            }
            let json = serde_json::to_string(&attachments)
                .map_err(|_| CoreError::Validation("Draft attachments unavailable"))?;
            let now = Timestamp::now();
            conn.execute(
                "UPDATE local_drafts SET attachments_json = ?1, updated_at = ?2, updated_at_ms = ?3 \
                 WHERE draft_id = ?4 AND account_id = ?5",
                params![
                    json,
                    now.to_string(),
                    now.as_millisecond(),
                    id.as_str(),
                    acct.as_str(),
                ],
            )
            .map_err(|err| CoreError::from_rusqlite("append_local_draft_attachment", &err))?;
            conn.query_row(
                "SELECT draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
                        to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
                        references_header, attachments_json, updated_at, updated_at_ms \
                 FROM local_drafts WHERE draft_id = ?1",
                params![id.as_str()],
                decode_local_draft_row,
            )
            .map_err(|err| CoreError::from_rusqlite("append_local_draft_attachment", &err))
        })
        .await
    }

    /// Removes one attachment record, rejecting account mismatch.
    pub async fn remove_local_draft_attachment(
        &self,
        draft_id: &DraftId,
        account_id: &AccountId,
        attachment_id: &AttachmentId,
    ) -> Result<LocalDraft, CoreError> {
        let id = draft_id.clone();
        let acct = account_id.clone();
        let att_id = attachment_id.clone();
        self.write_immediate_core("remove_local_draft_attachment", move |conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT account_id, attachments_json FROM local_drafts WHERE draft_id = ?1",
                    params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("remove_local_draft_attachment", &err))?;
            let Some((existing_account, attachments_json)) = row else {
                return Err(CoreError::Validation("Draft not found"));
            };
            if existing_account != acct.as_str() {
                return Err(CoreError::Validation("Draft account mismatch"));
            }
            let mut attachments = decode_attachments_json(&attachments_json);
            attachments.retain(|existing| existing.attachment_id != att_id);
            let json = serde_json::to_string(&attachments)
                .map_err(|_| CoreError::Validation("Draft attachments unavailable"))?;
            let now = Timestamp::now();
            conn.execute(
                "UPDATE local_drafts SET attachments_json = ?1, updated_at = ?2, updated_at_ms = ?3 \
                 WHERE draft_id = ?4 AND account_id = ?5",
                params![
                    json,
                    now.to_string(),
                    now.as_millisecond(),
                    id.as_str(),
                    acct.as_str(),
                ],
            )
            .map_err(|err| CoreError::from_rusqlite("remove_local_draft_attachment", &err))?;
            conn.query_row(
                "SELECT draft_id, account_id, thread_id, draft_kind, sender_identity_id, \
                        to_addrs, cc_addrs, bcc_addrs, subject, body_text, in_reply_to, \
                        references_header, attachments_json, updated_at, updated_at_ms \
                 FROM local_drafts WHERE draft_id = ?1",
                params![id.as_str()],
                decode_local_draft_row,
            )
            .map_err(|err| CoreError::from_rusqlite("remove_local_draft_attachment", &err))
        })
        .await
    }
}
