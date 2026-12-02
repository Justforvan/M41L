//! Account, identity, and snapshot queries and atomic mutations for `SqliteStore`.

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::SqliteStore;
use super::sync::{
    clear_non_pending_folder_messages_sync, load_all_folder_mappings_inner,
    load_all_remote_folders_inner, load_folder_mappings_inner, load_remote_folders_inner,
};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AccountRemovalInspection, AccountSummary, AppSettings,
    AppSnapshot, EnvelopeFromMode, FolderMapping, FolderMappingSource, ProviderKind,
    SenderIdentity, SenderIdentityId, StandardFolder, SyncInterval, TlsMode,
    canonical_remote_folder_name, validate_sender_identity_input,
};
use crate::error::CoreError;
use crate::presets::preset_for;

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

    /// Atomically applies an offline sender-identity preference mutation in one `BEGIN IMMEDIATE`
    /// transaction while enforcing `UNIQUE(account_id) WHERE is_default = 1` and deletion guards.
    pub async fn apply_account_preference_update(
        &self,
        account_id: &AccountId,
        update: AccountPreferenceUpdate,
    ) -> Result<AccountSummary, CoreError> {
        let acct_id = account_id.clone();
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        self.write_immediate_core("apply_account_preference_update", move |conn| {
            let account_exists = conn
                .query_row(
                    "SELECT 1 FROM accounts WHERE account_id = ?1",
                    rusqlite::params![acct_id.as_str()],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))?
                .is_some();
            if !account_exists {
                return Err(CoreError::Validation("Account not found"));
            }

            match update {
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name,
                    email_address,
                } => {
                    validate_sender_identity_input(&display_name, &email_address)?;
                    let identity_id = SenderIdentityId::new_v7();
                    conn.execute(
                        "INSERT INTO sender_identities (
                            identity_id, account_id, display_name, email_address, is_default,
                            created_at, created_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                        rusqlite::params![
                            identity_id.as_str(),
                            acct_id.as_str(),
                            display_name.trim(),
                            email_address.trim(),
                            now_iso,
                            now_ms,
                        ],
                    )
                    .map_err(|err| {
                        CoreError::from_rusqlite("apply_account_preference_update", &err)
                    })?;
                }
                AccountPreferenceUpdate::SetDefaultSenderIdentity { identity_id } => {
                    if !sender_identity_exists(conn, &acct_id, &identity_id)? {
                        return Err(CoreError::Validation("Sender identity not found"));
                    }
                    // Clear existing default first so UNIQUE(account_id) WHERE is_default = 1 never conflicts.
                    conn.execute(
                        "UPDATE sender_identities SET is_default = 0 WHERE account_id = ?1 AND is_default = 1",
                        rusqlite::params![acct_id.as_str()],
                    )
                    .map_err(|err| {
                        CoreError::from_rusqlite("apply_account_preference_update", &err)
                    })?;
                    let affected = conn
                        .execute(
                            "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    if affected != 1 {
                        return Err(CoreError::Validation("Sender identity not found"));
                    }
                }
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id,
                    promote_default_to,
                } => {
                    let target_default: Option<i64> = conn
                        .query_row(
                            "SELECT is_default FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    let Some(is_default_flag) = target_default else {
                        return Err(CoreError::Validation("Sender identity not found"));
                    };

                    let total_count: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                            rusqlite::params![acct_id.as_str()],
                            |row| row.get(0),
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    if total_count <= 1 {
                        return Err(CoreError::Validation("Cannot delete sole sender identity"));
                    }

                    let target_is_default = is_default_flag != 0;
                    if target_is_default {
                        let Some(next_id) = promote_default_to else {
                            return Err(CoreError::Validation(
                                "Cannot delete default sender identity",
                            ));
                        };
                        if next_id == identity_id {
                            return Err(CoreError::Validation(
                                "Cannot promote deleted sender identity",
                            ));
                        }
                        if !sender_identity_exists(conn, &acct_id, &next_id)? {
                            return Err(CoreError::Validation("Sender identity not found"));
                        }

                        // Delete old default before promoting next_id so the partial unique index stays valid.
                        conn.execute(
                            "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                        conn.execute(
                            "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![next_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    } else if let Some(next_id) = promote_default_to {
                        if next_id == identity_id {
                            return Err(CoreError::Validation(
                                "Cannot promote deleted sender identity",
                            ));
                        }
                        if !sender_identity_exists(conn, &acct_id, &next_id)? {
                            return Err(CoreError::Validation("Sender identity not found"));
                        }
                        conn.execute(
                            "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                        conn.execute(
                            "UPDATE sender_identities SET is_default = 0 WHERE account_id = ?1 AND is_default = 1",
                            rusqlite::params![acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                        conn.execute(
                            "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![next_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    } else {
                        conn.execute(
                            "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    }
                }
                AccountPreferenceUpdate::SetSyncInterval { sync_interval } => {
                    conn.execute(
                        "UPDATE accounts SET sync_interval = ?1, updated_at = ?2, updated_at_ms = ?3 \
                         WHERE account_id = ?4",
                        rusqlite::params![
                            sync_interval.as_db_str(),
                            now_iso,
                            now_ms,
                            acct_id.as_str(),
                        ],
                    )
                    .map_err(|err| {
                        CoreError::from_rusqlite("apply_account_preference_update", &err)
                    })?;
                }
                AccountPreferenceUpdate::SetFolderMapping {
                    standard_folder,
                    remote_folder_name,
                } => {
                    if standard_folder == StandardFolder::Inbox {
                        return Err(CoreError::Validation("Inbox mapping cannot be changed"));
                    }
                    if standard_folder == StandardFolder::Drafts {
                        return Err(CoreError::Validation("Drafts is local-only"));
                    }

                    let previous_remote: Option<String> = conn
                        .query_row(
                            "SELECT remote_folder_name FROM folder_mappings \
                             WHERE account_id = ?1 AND standard_folder = ?2",
                            rusqlite::params![acct_id.as_str(), standard_folder.as_db_str()],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;

                    match remote_folder_name {
                        Some(raw_remote) => {
                            let trimmed = raw_remote.trim();
                            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                                return Err(CoreError::Validation("Invalid folder name"));
                            }
                            let canonical = canonical_remote_folder_name(trimmed);
                            if canonical == "INBOX" {
                                return Err(CoreError::Validation("Cannot map folder to INBOX"));
                            }

                            let collision: Option<String> = conn
                                .query_row(
                                    "SELECT standard_folder FROM folder_mappings \
                                     WHERE account_id = ?1 AND remote_folder_name = ?2 \
                                       AND standard_folder != ?3",
                                    rusqlite::params![
                                        acct_id.as_str(),
                                        canonical,
                                        standard_folder.as_db_str(),
                                    ],
                                    |row| row.get(0),
                                )
                                .optional()
                                .map_err(|err| {
                                    CoreError::from_rusqlite(
                                        "apply_account_preference_update",
                                        &err,
                                    )
                                })?;
                            if collision.is_some() {
                                return Err(CoreError::Validation("Folder already mapped"));
                            }

                            let changed = previous_remote.as_deref() != Some(canonical.as_str());
                            if changed && let Some(old_remote) = previous_remote.as_deref() {
                                clear_non_pending_folder_messages_sync(conn, &acct_id, old_remote)
                                    .map_err(|err| {
                                        CoreError::from_rusqlite(
                                            "apply_account_preference_update",
                                            &err,
                                        )
                                    })?;
                            }

                            conn.execute(
                                "INSERT INTO folder_mappings ( \
                                    account_id, standard_folder, remote_folder_name, source, \
                                    uidvalidity, last_synced_uid, updated_at_ms \
                                 ) VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5) \
                                 ON CONFLICT(account_id, standard_folder) DO UPDATE SET \
                                    remote_folder_name = excluded.remote_folder_name, \
                                    source = excluded.source, \
                                    uidvalidity = CASE WHEN folder_mappings.remote_folder_name = excluded.remote_folder_name \
                                                       THEN folder_mappings.uidvalidity ELSE NULL END, \
                                    last_synced_uid = CASE WHEN folder_mappings.remote_folder_name = excluded.remote_folder_name \
                                                           THEN folder_mappings.last_synced_uid ELSE NULL END, \
                                    updated_at_ms = excluded.updated_at_ms",
                                rusqlite::params![
                                    acct_id.as_str(),
                                    standard_folder.as_db_str(),
                                    canonical,
                                    FolderMappingSource::ManualOverride.as_db_str(),
                                    now_ms,
                                ],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                        }
                        None => {
                            if let Some(old_remote) = previous_remote.as_deref() {
                                clear_non_pending_folder_messages_sync(conn, &acct_id, old_remote)
                                    .map_err(|err| {
                                        CoreError::from_rusqlite(
                                            "apply_account_preference_update",
                                            &err,
                                        )
                                    })?;
                            }
                            conn.execute(
                                "DELETE FROM folder_mappings \
                                 WHERE account_id = ?1 AND standard_folder = ?2",
                                rusqlite::params![acct_id.as_str(), standard_folder.as_db_str()],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                        }
                    }
                }
            }

            load_account_summary_inner(conn, &acct_id)
                .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))?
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
         envelope_from_mode, sync_interval, notifications_enabled \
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
         envelope_from_mode, sync_interval, notifications_enabled \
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

    Ok(AppSnapshot { settings, accounts })
}
