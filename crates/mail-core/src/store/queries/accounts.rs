//! Atomic account insert, connection update, and cascade delete mutations.

use jiff::Timestamp;
use rusqlite::OptionalExtension;

use super::{NewAccountRecord, UpdateAccountConnectionRecord, load_account_summary_inner};
use crate::domain::{
    AccountId, AccountSummary, EnvelopeFromMode, ProviderKind, SenderIdentity,
};
use crate::error::CoreError;
use crate::presets::preset_for;
use crate::store::SqliteStore;

impl SqliteStore {
    /// Atomically inserts a verified account, its default sender identity (`is_default = 1`),
    /// and sets `app_settings.default_account_id` if currently `NULL` in one `BEGIN IMMEDIATE` transaction.
    pub async fn insert_account_with_default_identity(
        &self,
        record: NewAccountRecord,
    ) -> Result<AccountSummary, CoreError> {
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        let summary = AccountSummary {
            account_id: record.account_id.clone(),
            display_name: record.display_name.clone(),
            provider_kind: record.provider_kind,
            imap_host: record.imap_host.clone(),
            imap_port: record.imap_port,
            imap_tls_mode: record.imap_tls_mode,
            imap_username: record.imap_username.clone(),
            smtp_host: record.smtp_host.clone(),
            smtp_port: record.smtp_port,
            smtp_tls_mode: record.smtp_tls_mode,
            smtp_username: record.smtp_username.clone(),
            auto_saves_sent: record.auto_saves_sent,
            envelope_from_mode: record.envelope_from_mode,
            sync_interval: record.sync_interval,
            notifications_enabled: record.notifications_enabled,
            sender_identities: vec![SenderIdentity {
                identity_id: record.default_identity_id.clone(),
                account_id: record.account_id.clone(),
                display_name: record.identity_display_name.clone(),
                email_address: record.from_email.clone(),
                is_default: true,
            }],
            folder_mappings: Vec::new(),
            remote_folders: Vec::new(),
            initial_sync_completed: false,
        };

        self.write_immediate("insert_account_with_default_identity", move |conn| {
            conn.execute(
                "INSERT INTO accounts (
                    account_id, display_name, provider_kind,
                    imap_host, imap_port, imap_tls_mode, imap_username,
                    smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                    auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                    created_at, created_at_ms, updated_at, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?16, ?17)",
                rusqlite::params![
                    record.account_id.as_str(),
                    record.display_name,
                    record.provider_kind.as_db_str(),
                    record.imap_host,
                    record.imap_port,
                    record.imap_tls_mode.as_db_str(),
                    record.imap_username,
                    record.smtp_host,
                    record.smtp_port,
                    record.smtp_tls_mode.as_db_str(),
                    record.smtp_username,
                    i64::from(record.auto_saves_sent),
                    record.envelope_from_mode.as_db_str(),
                    record.sync_interval.as_db_str(),
                    i64::from(record.notifications_enabled),
                    now_iso,
                    now_ms,
                ],
            )?;

            conn.execute(
                "INSERT INTO sender_identities (
                    identity_id, account_id, display_name, email_address, is_default,
                    created_at, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
                rusqlite::params![
                    record.default_identity_id.as_str(),
                    record.account_id.as_str(),
                    record.identity_display_name,
                    record.from_email,
                    now_iso,
                    now_ms,
                ],
            )?;

            conn.execute(
                "UPDATE app_settings
                 SET default_account_id = ?1, updated_at_ms = ?2
                 WHERE id = 1 AND default_account_id IS NULL",
                rusqlite::params![record.account_id.as_str(), now_ms],
            )?;

            Ok(())
        })
        .await?;

        Ok(summary)
    }

    /// Atomically updates an existing account's connection fields in `BEGIN IMMEDIATE` without
    /// modifying `sender_identities`, preserving `auto_saves_sent`/`envelope_from_mode` unless
    /// `provider_kind` changes.
    pub async fn update_account_connection(
        &self,
        record: UpdateAccountConnectionRecord,
    ) -> Result<AccountSummary, CoreError> {
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        self.write_immediate_core("update_account_connection", move |conn| {
            let existing: Option<(String, i64, String)> = conn
                .query_row(
                    "SELECT provider_kind, auto_saves_sent, envelope_from_mode \
                     FROM accounts WHERE account_id = ?1",
                    rusqlite::params![record.account_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?;

            let Some((existing_provider_raw, existing_auto_saves, existing_env_from_raw)) =
                existing
            else {
                return Err(CoreError::Validation("Account not found"));
            };

            let existing_provider = ProviderKind::from_db_str(&existing_provider_raw).map_err(
                |_| {
                    CoreError::from_rusqlite(
                        "update_account_connection",
                        &rusqlite::Error::InvalidQuery,
                    )
                },
            )?;
            let existing_env_from = EnvelopeFromMode::from_db_str(&existing_env_from_raw).map_err(
                |_| {
                    CoreError::from_rusqlite(
                        "update_account_connection",
                        &rusqlite::Error::InvalidQuery,
                    )
                },
            )?;

            let (auto_saves_sent, envelope_from_mode) =
                if existing_provider == record.provider_kind {
                    (existing_auto_saves != 0, existing_env_from)
                } else {
                    let preset = preset_for(record.provider_kind);
                    (preset.auto_saves_sent, preset.envelope_from_mode)
                };

            let affected = conn
                .execute(
                    "UPDATE accounts SET \
                        display_name = ?1, \
                        provider_kind = ?2, \
                        imap_host = ?3, \
                        imap_port = ?4, \
                        imap_tls_mode = ?5, \
                        imap_username = ?6, \
                        smtp_host = ?7, \
                        smtp_port = ?8, \
                        smtp_tls_mode = ?9, \
                        smtp_username = ?10, \
                        auto_saves_sent = ?11, \
                        envelope_from_mode = ?12, \
                        updated_at = ?13, \
                        updated_at_ms = ?14 \
                     WHERE account_id = ?15",
                    rusqlite::params![
                        record.display_name,
                        record.provider_kind.as_db_str(),
                        record.imap_host,
                        record.imap_port,
                        record.imap_tls_mode.as_db_str(),
                        record.imap_username,
                        record.smtp_host,
                        record.smtp_port,
                        record.smtp_tls_mode.as_db_str(),
                        record.smtp_username,
                        i64::from(auto_saves_sent),
                        envelope_from_mode.as_db_str(),
                        now_iso,
                        now_ms,
                        record.account_id.as_str(),
                    ],
                )
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?;

            if affected != 1 {
                return Err(CoreError::Validation("Account not found"));
            }

            load_account_summary_inner(conn, &record.account_id)
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?
                .ok_or(CoreError::Validation("Account not found"))
        })
        .await
    }

    /// Atomically deletes an account (`ON DELETE CASCADE` removes child rows) and promotes the
    /// oldest remaining account into `app_settings.default_account_id` when it becomes `NULL`.
    pub async fn delete_account(&self, account_id: &AccountId) -> Result<(), CoreError> {
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("delete_account", move |conn| {
            let affected = conn
                .execute(
                    "DELETE FROM accounts WHERE account_id = ?1",
                    rusqlite::params![acct_id.as_str()],
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

            if affected != 1 {
                return Err(CoreError::Validation("Account not found"));
            }

            let current_default: Option<String> = conn
                .query_row(
                    "SELECT default_account_id FROM app_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

            if current_default.is_none() {
                let next_default: Option<String> = conn
                    .query_row(
                        "SELECT account_id FROM accounts ORDER BY created_at_ms ASC, account_id ASC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

                conn.execute(
                    "UPDATE app_settings SET default_account_id = ?1, updated_at_ms = ?2 WHERE id = 1",
                    rusqlite::params![next_default, now_ms],
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;
            }

            Ok(())
        })
        .await
    }
}
