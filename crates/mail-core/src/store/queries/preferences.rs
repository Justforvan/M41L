//! Atomic account preference, sender-identity, folder-mapping, and sync-interval mutations.

use jiff::Timestamp;
use rusqlite::OptionalExtension;

use super::{load_account_summary_inner, sender_identity_exists};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AccountSummary, AppSettings, FolderMappingSource,
    SenderIdentityId, StandardFolder, canonical_remote_folder_name, validate_sender_identity_input,
};
use crate::error::CoreError;
use crate::store::SqliteStore;
use crate::store::sync::clear_non_pending_folder_messages_sync;

impl SqliteStore {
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
                AccountPreferenceUpdate::SetNotificationsEnabled { enabled } => {
                    conn.execute(
                        "UPDATE accounts SET notifications_enabled = ?1, updated_at = ?2, updated_at_ms = ?3 \
                         WHERE account_id = ?4",
                        rusqlite::params![
                            i64::from(enabled),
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
                                if matches!(
                                    standard_folder,
                                    StandardFolder::Sent | StandardFolder::Trash
                                ) {
                                    conn.execute(
                                        "DELETE FROM expunge_tombstones \
                                         WHERE account_id = ?1 AND standard_folder = ?2",
                                        rusqlite::params![
                                            acct_id.as_str(),
                                            standard_folder.as_db_str()
                                        ],
                                    )
                                    .map_err(|err| {
                                        CoreError::from_rusqlite(
                                            "apply_account_preference_update",
                                            &err,
                                        )
                                    })?;
                                }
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
                                if matches!(
                                    standard_folder,
                                    StandardFolder::Sent | StandardFolder::Trash
                                ) {
                                    conn.execute(
                                        "DELETE FROM expunge_tombstones \
                                         WHERE account_id = ?1 AND standard_folder = ?2",
                                        rusqlite::params![
                                            acct_id.as_str(),
                                            standard_folder.as_db_str()
                                        ],
                                    )
                                    .map_err(|err| {
                                        CoreError::from_rusqlite(
                                            "apply_account_preference_update",
                                            &err,
                                        )
                                    })?;
                                }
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

    /// Persists the global notification mute offline and returns the refreshed settings singleton.
    pub async fn update_global_notifications_enabled(
        &self,
        enabled: bool,
    ) -> Result<AppSettings, CoreError> {
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate_core("update_global_notifications_enabled", move |conn| {
            conn.execute(
                "UPDATE app_settings SET global_notifications_enabled = ?1, updated_at_ms = ?2 \
                 WHERE id = 1",
                rusqlite::params![i64::from(enabled), now_ms],
            )
            .map_err(|err| CoreError::from_rusqlite("update_global_notifications_enabled", &err))?;
            load_app_settings(conn)
        })
        .await
    }
}

/// Decodes the `app_settings` singleton row.
pub(crate) fn load_app_settings(conn: &rusqlite::Connection) -> Result<AppSettings, CoreError> {
    conn.query_row(
        "SELECT global_notifications_enabled, default_account_id, updated_at_ms \
         FROM app_settings WHERE id = 1",
        [],
        |row| {
            let default_raw: Option<String> = row.get(1)?;
            let default_account_id = match default_raw {
                Some(raw) => {
                    Some(AccountId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?)
                }
                None => None,
            };
            Ok(AppSettings {
                global_notifications_enabled: row.get::<_, i64>(0)? != 0,
                default_account_id,
                updated_at_ms: row.get(2)?,
            })
        },
    )
    .map_err(|err| CoreError::from_rusqlite("load_app_settings", &err))
}
