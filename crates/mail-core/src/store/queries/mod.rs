//! Account, identity, and snapshot queries and atomic mutations for `SqliteStore`.

mod accounts;
mod drafts;
mod mailbox;
mod outbox;
mod preferences;
mod replay;
mod thread;
mod triage;

pub(crate) use drafts::{
    DraftSeedSource, expected_draft_blob_path, load_local_draft_sync,
    load_quick_reply_for_thread_sync, load_thread_account_sync,
    load_thread_messages_for_draft_seed_sync, query_draft_list_page_sync,
};
pub(crate) use outbox::{expected_outbox_attachment_path, expected_outbox_eml_path};

pub use outbox::{CompleteOutboxSend, LocalSentAttachment};
pub use replay::{ConfirmMoveOutcome, ConfirmedMove, PendingOpRecord};

pub(crate) use mailbox::{
    query_account_unread_counts_sync, query_folder_counts_sync, query_thread_list_page_sync,
};
pub(crate) use thread::{
    AttachmentFetchTarget, load_attachment_fetch_target_sync,
    load_attachment_fetch_targets_for_message_sync, load_inline_cid_attachments_sync,
    load_message_fetch_target_sync, load_non_inline_attachments_sync, load_thread_detail_sync,
    resolve_display_body_plain,
};

use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::SqliteStore;
use super::sync::{
    load_all_folder_mappings_inner, load_all_remote_folders_inner, load_folder_mappings_inner,
    load_remote_folders_inner,
};
use crate::domain::{
    AccountId, AccountRemovalInspection, AccountSummary, AppSettings, AppSnapshot,
    EnvelopeFromMode, FolderMapping, ProviderKind, SenderIdentity, SenderIdentityId, SyncInterval,
    TlsMode,
};
use crate::error::CoreError;

/// Record inserted atomically by `SqliteStore::insert_account_with_default_identity`.
#[derive(Debug, Clone)]
pub struct NewAccountRecord {
    pub account_id: AccountId,
    pub default_identity_id: SenderIdentityId,
    pub display_name: String,
    pub identity_display_name: String,
    pub from_email: String,
    pub provider_kind: ProviderKind,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    pub auto_saves_sent: bool,
    pub envelope_from_mode: EnvelopeFromMode,
    pub sync_interval: SyncInterval,
    pub notifications_enabled: bool,
}

/// Record updated atomically by `SqliteStore::update_account_connection`.
#[derive(Debug, Clone)]
pub struct UpdateAccountConnectionRecord {
    pub account_id: AccountId,
    pub display_name: String,
    pub provider_kind: ProviderKind,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
}

impl SqliteStore {
    /// Loads the current UI snapshot from the read-only pool.
    pub async fn load_snapshot(&self) -> Result<AppSnapshot, CoreError> {
        self.read_pool
            .read("load_snapshot", load_snapshot_sync)
            .await
    }

    /// Loads one account summary with its decoupled sender identities from the read-only pool.
    pub async fn load_account_summary(
        &self,
        account_id: &AccountId,
    ) -> Result<Option<AccountSummary>, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("load_account_summary", move |conn| {
                load_account_summary_sync(conn, &acct_id)
            })
            .await
    }

    /// Counts unsent local drafts and non-sent outbox items for `account_id` without mutating SQLite.
    pub async fn inspect_account_removal(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountRemovalInspection, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("inspect_account_removal", move |conn| {
                inspect_account_removal_sync(conn, &acct_id)
            })
            .await?
            .ok_or(CoreError::Validation("Account not found"))
    }
}

fn with_read_txn<T>(
    conn: &SyncConnection,
    f: impl FnOnce(&SyncConnection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute_batch("BEGIN DEFERRED;")?;
    match f(conn) {
        Ok(value) => {
            if let Err(err) = conn.execute_batch("COMMIT;") {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(err);
            }
            Ok(value)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

pub(crate) fn load_account_summary_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountSummary>> {
    with_read_txn(conn, |conn| load_account_summary_inner(conn, account_id))
}

pub(crate) fn inspect_account_removal_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountRemovalInspection>> {
    with_read_txn(conn, |conn| inspect_account_removal_inner(conn, account_id))
}

pub(crate) fn load_snapshot_sync(conn: &SyncConnection) -> rusqlite::Result<AppSnapshot> {
    // Pin all three SELECTs to one consistent WAL read snapshot.
    with_read_txn(conn, load_snapshot_inner)
}

fn sender_identity_exists(
    conn: &SyncConnection,
    account_id: &AccountId,
    identity_id: &SenderIdentityId,
) -> Result<bool, CoreError> {
    conn.query_row(
        "SELECT 1 FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
        rusqlite::params![identity_id.as_str(), account_id.as_str()],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
    .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))
}

fn decode_sender_identity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SenderIdentity> {
    let id_raw: String = row.get(0)?;
    let acct_raw: String = row.get(1)?;
    let display_name: String = row.get(2)?;
    let email_address: String = row.get(3)?;
    let is_default: i64 = row.get(4)?;
    Ok(SenderIdentity {
        identity_id: SenderIdentityId::parse(&id_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        account_id: AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        display_name,
        email_address,
        is_default: is_default != 0,
    })
}

fn decode_account_row(
    row: &rusqlite::Row<'_>,
    sender_identities: Vec<SenderIdentity>,
    folder_mappings: Vec<FolderMapping>,
    remote_folders: Vec<String>,
) -> rusqlite::Result<AccountSummary> {
    let acct_raw: String = row.get(0)?;
    let account_id = AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let provider_raw: String = row.get(2)?;
    let imap_tls_raw: String = row.get(5)?;
    let smtp_tls_raw: String = row.get(9)?;
    let env_from_raw: String = row.get(12)?;
    let sync_raw: String = row.get(13)?;

    Ok(AccountSummary {
        account_id,
        display_name: row.get(1)?,
        provider_kind: ProviderKind::from_db_str(&provider_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        imap_host: row.get(3)?,
        imap_port: row.get::<_, u16>(4)?,
        imap_tls_mode: TlsMode::from_db_str(&imap_tls_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        imap_username: row.get(6)?,
        smtp_host: row.get(7)?,
        smtp_port: row.get::<_, u16>(8)?,
        smtp_tls_mode: TlsMode::from_db_str(&smtp_tls_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        smtp_username: row.get(10)?,
        auto_saves_sent: row.get::<_, i64>(11)? != 0,
        envelope_from_mode: EnvelopeFromMode::from_db_str(&env_from_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        sync_interval: SyncInterval::from_db_str(&sync_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        notifications_enabled: row.get::<_, i64>(14)? != 0,
        sender_identities,
        folder_mappings,
        remote_folders,
        initial_sync_completed: row.get::<_, i64>(15)? != 0,
    })
}

fn table_exists(conn: &SyncConnection, table_name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![table_name],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
}

fn inspect_account_removal_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountRemovalInspection>> {
    let display_name: Option<String> = conn
        .query_row(
            "SELECT display_name FROM accounts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;

    let Some(display_name) = display_name else {
        return Ok(None);
    };

    let unsent_drafts_count = if table_exists(conn, "local_drafts")? {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM local_drafts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )?;
        u64::try_from(count).unwrap_or(0)
    } else {
        0
    };

    let pending_outbox_count = if table_exists(conn, "outbox_items")? {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM outbox_items WHERE account_id = ?1 AND COALESCE(LOWER(state), '') != 'sent'",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )?;
        u64::try_from(count).unwrap_or(0)
    } else {
        0
    };

    Ok(Some(AccountRemovalInspection {
        account_id: account_id.clone(),
        display_name,
        unsent_drafts_count,
        pending_outbox_count,
    }))
}

fn load_account_summary_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountSummary>> {
    let mut ident_stmt = conn.prepare(
        "SELECT identity_id, account_id, display_name, email_address, is_default \
         FROM sender_identities WHERE account_id = ?1 \
         ORDER BY is_default DESC, created_at_ms ASC, identity_id ASC",
    )?;
    let identities = ident_stmt
        .query_map(
            rusqlite::params![account_id.as_str()],
            decode_sender_identity_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let folder_mappings = load_folder_mappings_inner(conn, account_id)?;
    let remote_folders = load_remote_folders_inner(conn, account_id)?;

    conn.query_row(
        "SELECT account_id, display_name, provider_kind, imap_host, imap_port, imap_tls_mode, \
         imap_username, smtp_host, smtp_port, smtp_tls_mode, smtp_username, auto_saves_sent, \
         envelope_from_mode, sync_interval, notifications_enabled, initial_sync_completed \
         FROM accounts WHERE account_id = ?1",
        rusqlite::params![account_id.as_str()],
        |row| {
            decode_account_row(
                row,
                identities.clone(),
                folder_mappings.clone(),
                remote_folders.clone(),
            )
        },
    )
    .optional()
}

fn load_snapshot_inner(conn: &SyncConnection) -> rusqlite::Result<AppSnapshot> {
    let settings = conn.query_row(
        "SELECT global_notifications_enabled, default_account_id, updated_at_ms FROM app_settings WHERE id = 1",
        [],
        |row| {
            let enabled: i64 = row.get(0)?;
            let default_raw: Option<String> = row.get(1)?;
            let updated_at_ms: i64 = row.get(2)?;
            let default_account_id = match default_raw {
                Some(raw) => {
                    Some(AccountId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?)
                }
                None => None,
            };
            Ok(AppSettings {
                global_notifications_enabled: enabled != 0,
                default_account_id,
                updated_at_ms,
            })
        },
    )?;

    let mut ident_stmt = conn.prepare(
        "SELECT identity_id, account_id, display_name, email_address, is_default \
         FROM sender_identities ORDER BY account_id ASC, is_default DESC, created_at_ms ASC, identity_id ASC",
    )?;
    let identities = ident_stmt
        .query_map([], decode_sender_identity_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let all_mappings = load_all_folder_mappings_inner(conn)?;
    let all_remote_folders = load_all_remote_folders_inner(conn)?;

    let mut acct_stmt = conn.prepare(
        "SELECT account_id, display_name, provider_kind, imap_host, imap_port, imap_tls_mode, \
         imap_username, smtp_host, smtp_port, smtp_tls_mode, smtp_username, auto_saves_sent, \
         envelope_from_mode, sync_interval, notifications_enabled, initial_sync_completed \
         FROM accounts ORDER BY created_at_ms ASC, account_id ASC",
    )?;

    let accounts = acct_stmt
        .query_map([], |row| {
            let acct_raw: String = row.get(0)?;
            let account_id =
                AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let account_identities = identities
                .iter()
                .filter(|id| id.account_id == account_id)
                .cloned()
                .collect();
            let account_mappings = all_mappings
                .iter()
                .filter(|m| m.account_id == account_id)
                .cloned()
                .collect();
            let account_remotes = all_remote_folders
                .get(&account_id)
                .cloned()
                .unwrap_or_default();
            decode_account_row(row, account_identities, account_mappings, account_remotes)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let outbox_items = outbox::list_unsent_outbox_items_sync(conn)?;

    Ok(AppSnapshot {
        settings,
        accounts,
        outbox_items,
    })
}
