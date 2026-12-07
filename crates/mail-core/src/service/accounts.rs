//! Account connection testing, updates, sender-identity preferences, and 5-step AD-3 removal.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::guards::{
    AccountFenceGuard, KeyringRollbackGuard, KeyringWriteSync, SlotRestore, snapshot_slot,
};
use super::{CoreEvent, CoreHandle, RefreshSignal};
use crate::credentials::CredentialSlot;
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AccountRemovalInspection, AccountSummary,
    AddAccountRequest, UpdateAccountConnectionRequest, validate_account_request,
    validate_sender_identity_input, validate_update_account_connection_request,
};
use crate::error::CoreError;
use crate::net::ConnectionParams;
use crate::store::UpdateAccountConnectionRecord;

/// One IMAP or SMTP probe for an account that is not saved yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupProtocol {
    Imap,
    Smtp,
}

impl CoreHandle {
    /// Validates the whole request, then probes exactly one protocol. Writes nothing.
    pub async fn test_account_setup(
        &self,
        req: &AddAccountRequest,
        protocol: SetupProtocol,
    ) -> Result<(), CoreError> {
        validate_account_request(req)?;
        match protocol {
            SetupProtocol::Imap => {
                let params = ConnectionParams {
                    host: req.imap_host.trim().to_owned(),
                    port: req.imap_port,
                    tls_mode: req.imap_tls_mode,
                    username: req.imap_username.trim().to_owned(),
                    password: req.imap_password.clone(),
                };
                self.imap.verify_connection(&params).await
            }
            SetupProtocol::Smtp => {
                let params = ConnectionParams {
                    host: req.smtp_host.trim().to_owned(),
                    port: req.smtp_port,
                    tls_mode: req.smtp_tls_mode,
                    username: req.smtp_username.trim().to_owned(),
                    password: req.smtp_password.clone(),
                };
                self.smtp.verify_connection(&params).await
            }
        }
    }

    /// Loads persisted connection parameters and stored credentials for `account_id`, then runs
    /// live IMAP and SMTP TLS verification without mutating SQLite or the OS keyring.
    pub async fn test_account_connection(&self, account_id: &AccountId) -> Result<(), CoreError> {
        self.ensure_not_fenced(account_id)?;
        // Hold keyring_edit_lock across summary + keyring reads so concurrent connection edits
        // never expose torn credentials or uncommitted passwords paired with stale hosts.
        let (summary, imap_password, smtp_password) = {
            let _edit_lock = self.keyring_edit_lock.lock().await;
            self.ensure_not_fenced(account_id)?;
            let acct_id = account_id.clone();
            let summary = self
                .read_pool
                .read("test_account_connection", move |conn| {
                    crate::store::load_account_summary_sync(conn, &acct_id)
                })
                .await?
                .ok_or(CoreError::Validation("Account not found"))?;

            // Load both stored slots upfront so missing credentials abort before any network probes.
            let creds = Arc::clone(&self.credentials);
            let acct_for_read = summary.account_id.clone();
            let (imap_password, smtp_password) = tokio::task::spawn_blocking(move || {
                let imap_pass = creds.get(&acct_for_read, CredentialSlot::ImapPass)?;
                let smtp_pass = creds.get(&acct_for_read, CredentialSlot::SmtpPass)?;
                Ok::<_, CoreError>((imap_pass, smtp_pass))
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "test_account_connection_keyring",
                reason: "keyring_task_panicked",
            })??;
            (summary, imap_password, smtp_password)
        };

        let imap_params = ConnectionParams {
            host: summary.imap_host,
            port: summary.imap_port,
            tls_mode: summary.imap_tls_mode,
            username: summary.imap_username,
            password: imap_password,
        };
        self.imap.verify_connection(&imap_params).await?;

        let smtp_params = ConnectionParams {
            host: summary.smtp_host,
            port: summary.smtp_port,
            tls_mode: summary.smtp_tls_mode,
            username: summary.smtp_username,
            password: smtp_password,
        };
        self.smtp.verify_connection(&smtp_params).await?;

        tracing::info!(
            target: "mail_core::accounts",
            account_id = %account_id,
            "account_connection_verified"
        );
        Ok(())
    }

    /// Validates connection edits, reuses stored keyring passwords when omitted, verifies live
    /// IMAP + SMTP TLS connections, updates keyring with previous-secret rollback on write/DB
    /// failure or cancellation, commits SQLite atomically without touching `sender_identities`,
    /// and emits lossless `CoreEvent::AccountUpdated` + `RefreshSignal::SnapshotChanged`.
    pub async fn update_account_connection(
        &self,
        req: UpdateAccountConnectionRequest,
    ) -> Result<AccountSummary, CoreError> {
        validate_update_account_connection_request(&req)?;

        let account_id = req.account_id.clone();
        self.ensure_not_fenced(&account_id)?;
        let acct_lookup = account_id.clone();
        let _existing = self
            .read_pool
            .read("update_account_connection_lookup", move |conn| {
                crate::store::load_account_summary_sync(conn, &acct_lookup)
            })
            .await?
            .ok_or(CoreError::Validation("Account not found"))?;

        let display_name = req.display_name.trim().to_owned();
        let imap_host = req.imap_host.trim().to_owned();
        let imap_username = req.imap_username.trim().to_owned();
        let smtp_host = req.smtp_host.trim().to_owned();
        let smtp_username = req.smtp_username.trim().to_owned();

        let new_imap_pass = req.imap_password.clone();
        let new_smtp_pass = req.smtp_password.clone();
        let needs_keyring_write = new_imap_pass.is_some() || new_smtp_pass.is_some();

        // Resolve verification passwords before network probes (blank slots reuse stored keyring secrets).
        let (verify_imap_pass, verify_smtp_pass) =
            match (new_imap_pass.clone(), new_smtp_pass.clone()) {
                (Some(imap_pw), Some(smtp_pw)) => (imap_pw, smtp_pw),
                (opt_imap, opt_smtp) => {
                    // Lock keyring_edit_lock briefly so blank slots never read torn or uncommitted secrets.
                    let _edit_lock = self.keyring_edit_lock.lock().await;
                    self.ensure_not_fenced(&account_id)?;
                    let acct_recheck = account_id.clone();
                    let still_exists = self
                        .read_pool
                        .read("update_account_connection_pre_recheck", move |conn| {
                            crate::store::load_account_summary_sync(conn, &acct_recheck)
                        })
                        .await?
                        .is_some();
                    if !still_exists {
                        return Err(CoreError::Validation("Account not found"));
                    }
                    let creds = Arc::clone(&self.credentials);
                    let acct_for_read = account_id.clone();
                    tokio::task::spawn_blocking(move || {
                        let imap_pw = match opt_imap {
                            Some(pw) => pw,
                            None => creds.get(&acct_for_read, CredentialSlot::ImapPass)?,
                        };
                        let smtp_pw = match opt_smtp {
                            Some(pw) => pw,
                            None => creds.get(&acct_for_read, CredentialSlot::SmtpPass)?,
                        };
                        Ok::<_, CoreError>((imap_pw, smtp_pw))
                    })
                    .await
                    .map_err(|_| CoreError::Runtime {
                        op: "update_account_keyring",
                        reason: "keyring_task_panicked",
                    })??
                }
            };
        let reused_imap_pass = new_imap_pass.is_none().then(|| verify_imap_pass.clone());
        let reused_smtp_pass = new_smtp_pass.is_none().then(|| verify_smtp_pass.clone());

        let imap_params = ConnectionParams {
            host: imap_host.clone(),
            port: req.imap_port,
            tls_mode: req.imap_tls_mode,
            username: imap_username.clone(),
            password: verify_imap_pass,
        };
        self.imap.verify_connection(&imap_params).await?;

        let smtp_params = ConnectionParams {
            host: smtp_host.clone(),
            port: req.smtp_port,
            tls_mode: req.smtp_tls_mode,
            username: smtp_username.clone(),
            password: verify_smtp_pass,
        };
        self.smtp.verify_connection(&smtp_params).await?;

        // Serialize keyring snapshot/write/commit/rollback across concurrent edits and shutdown.
        let mut edit_guard = Some(Arc::clone(&self.keyring_edit_lock).lock_owned().await);
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "update_account_connection",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(&account_id)?;
        let acct_recheck = account_id.clone();
        let still_exists = self
            .read_pool
            .read("update_account_connection_recheck", move |conn| {
                crate::store::load_account_summary_sync(conn, &acct_recheck)
            })
            .await?
            .is_some();
        if !still_exists {
            return Err(CoreError::Validation("Account not found"));
        }
        if reused_imap_pass.is_some() || reused_smtp_pass.is_some() {
            let creds_for_recheck = Arc::clone(&self.credentials);
            let acct_for_recheck = account_id.clone();
            tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                if let Some(expected) = reused_imap_pass {
                    let current =
                        creds_for_recheck.get(&acct_for_recheck, CredentialSlot::ImapPass)?;
                    if current.expose_secret() != expected.expose_secret() {
                        return Err(CoreError::Runtime {
                            op: "update_account_connection",
                            reason: "credentials_changed_during_verification",
                        });
                    }
                }
                if let Some(expected) = reused_smtp_pass {
                    let current =
                        creds_for_recheck.get(&acct_for_recheck, CredentialSlot::SmtpPass)?;
                    if current.expose_secret() != expected.expose_secret() {
                        return Err(CoreError::Runtime {
                            op: "update_account_connection",
                            reason: "credentials_changed_during_verification",
                        });
                    }
                }
                Ok(())
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "update_account_keyring",
                reason: "keyring_task_panicked",
            })??;
        }
        let mut keyring_guard: Option<KeyringRollbackGuard> = None;
        let mut restore_plan: Option<SlotRestore> = None;

        if needs_keyring_write {
            let creds_for_snap = Arc::clone(&self.credentials);
            let acct_for_snap = account_id.clone();
            let snap_imap = new_imap_pass.is_some();
            let snap_smtp = new_smtp_pass.is_some();
            let restore = tokio::task::spawn_blocking(move || -> Result<SlotRestore, CoreError> {
                let imap = if snap_imap {
                    Some(snapshot_slot(
                        &*creds_for_snap,
                        &acct_for_snap,
                        CredentialSlot::ImapPass,
                    )?)
                } else {
                    None
                };
                let smtp = if snap_smtp {
                    Some(snapshot_slot(
                        &*creds_for_snap,
                        &acct_for_snap,
                        CredentialSlot::SmtpPass,
                    )?)
                } else {
                    None
                };
                Ok(SlotRestore { imap, smtp })
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "update_account_keyring",
                reason: "keyring_task_panicked",
            })??;

            let write_sync = Arc::new(KeyringWriteSync::new());
            keyring_guard = Some(KeyringRollbackGuard::new(
                Arc::clone(&self.credentials),
                account_id.clone(),
                Arc::clone(&write_sync),
                restore.clone(),
                edit_guard.take(),
            ));

            let creds_for_write = Arc::clone(&self.credentials);
            let acct_for_write = account_id.clone();
            let write_sync_for_write = Arc::clone(&write_sync);
            let restore_for_write = restore.clone();
            let keyring_res = tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                let _op = write_sync_for_write
                    .op_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                    return Err(CoreError::Runtime {
                        op: "update_account_keyring",
                        reason: "cancelled",
                    });
                }

                let mut wrote_imap = false;
                if let Some(imap_pw) = new_imap_pass {
                    creds_for_write.set(&acct_for_write, CredentialSlot::ImapPass, &imap_pw)?;
                    wrote_imap = true;
                    if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                        SlotRestore::restore_slot(
                            &*creds_for_write,
                            &acct_for_write,
                            CredentialSlot::ImapPass,
                            &restore_for_write.imap,
                        );
                        return Err(CoreError::Runtime {
                            op: "update_account_keyring",
                            reason: "cancelled",
                        });
                    }
                }

                if let Some(smtp_pw) = new_smtp_pass {
                    if let Err(err) =
                        creds_for_write.set(&acct_for_write, CredentialSlot::SmtpPass, &smtp_pw)
                    {
                        if wrote_imap {
                            SlotRestore::restore_slot(
                                &*creds_for_write,
                                &acct_for_write,
                                CredentialSlot::ImapPass,
                                &restore_for_write.imap,
                            );
                        }
                        return Err(err);
                    }
                    if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                        restore_for_write.apply(&*creds_for_write, &acct_for_write);
                        return Err(CoreError::Runtime {
                            op: "update_account_keyring",
                            reason: "cancelled",
                        });
                    }
                }

                Ok(())
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "update_account_keyring",
                reason: "keyring_task_panicked",
            })?;

            if let Err(err) = keyring_res {
                let _edit = keyring_guard.take().and_then(|mut guard| guard.disarm());
                return Err(err);
            }
            restore_plan = Some(restore);
        }

        let record = UpdateAccountConnectionRecord {
            account_id: account_id.clone(),
            display_name,
            provider_kind: req.provider_kind,
            imap_host,
            imap_port: req.imap_port,
            imap_tls_mode: req.imap_tls_mode,
            imap_username,
            smtp_host,
            smtp_port: req.smtp_port,
            smtp_tls_mode: req.smtp_tls_mode,
            smtp_username,
        };

        let store_guard = Arc::clone(&self.store).lock_owned().await;
        if store_guard.as_ref().is_none() {
            drop(store_guard);
            let edit_guard = keyring_guard
                .take()
                .and_then(|mut guard| guard.disarm())
                .or_else(|| edit_guard.take());
            if let Some(restore) = restore_plan {
                let creds_for_rollback = Arc::clone(&self.credentials);
                let acct_for_rollback = account_id;
                let _ = tokio::task::spawn_blocking(move || {
                    restore.apply(&*creds_for_rollback, &acct_for_rollback);
                    drop(edit_guard);
                })
                .await;
            } else {
                drop(edit_guard);
            }
            return Err(CoreError::Runtime {
                op: "update_account_connection",
                reason: "core_shut_down",
            });
        }

        // Run SQLite commit and previous-secret reconciliation in an uncancelled task so dropping
        // update_account_connection mid-commit cannot desync keyring and SQLite.
        let edit_guard = keyring_guard
            .take()
            .and_then(|mut guard| guard.disarm())
            .or_else(|| edit_guard.take());
        let creds_for_commit = Arc::clone(&self.credentials);
        let control_tx = self.control_tx.clone();
        let refresh_tx = self.refresh_tx.clone();
        let sync_supervisor = Arc::clone(&self.sync_supervisor);
        let outbox_supervisor = Arc::clone(&self.outbox_supervisor);
        let provider_kind = req.provider_kind;
        let commit_task = tokio::spawn(async move {
            let db_result = match store_guard.as_ref() {
                Some(store) => store.update_account_connection(record).await,
                None => Err(CoreError::Runtime {
                    op: "update_account_connection",
                    reason: "core_shut_down",
                }),
            };

            match db_result {
                Ok(summary) => {
                    drop(store_guard);
                    tracing::info!(
                        target: "mail_core::accounts",
                        account_id = %account_id,
                        provider = provider_kind.as_db_str(),
                        "account_updated"
                    );
                    outbox_supervisor.drop_transport(&account_id);
                    sync_supervisor.reload_account(&account_id, true).await;
                    let _ = control_tx.send(CoreEvent::AccountUpdated(account_id));
                    let _ = refresh_tx.send(RefreshSignal::SnapshotChanged);
                    drop(edit_guard);
                    Ok(summary)
                }
                Err(db_err) => {
                    if let Some(restore) = restore_plan {
                        let _ = tokio::task::spawn_blocking(move || {
                            restore.apply(&*creds_for_commit, &account_id);
                        })
                        .await;
                    }
                    drop(store_guard);
                    drop(edit_guard);
                    Err(db_err)
                }
            }
        });

        commit_task.await.map_err(|_| CoreError::Runtime {
            op: "update_account_connection",
            reason: "commit_task_panicked",
        })?
    }

    /// Applies an offline sender-identity preference mutation atomically in SQLite with zero
    /// network or keyring calls, then emits `CoreEvent::AccountUpdated` + `RefreshSignal::SnapshotChanged`.
    pub async fn update_account_preferences(
        &self,
        account_id: &AccountId,
        update: AccountPreferenceUpdate,
    ) -> Result<AccountSummary, CoreError> {
        self.ensure_not_fenced(account_id)?;
        if let AccountPreferenceUpdate::AddSenderIdentity {
            display_name,
            email_address,
        } = &update
        {
            validate_sender_identity_input(display_name, email_address)?;
        }

        // Serialize under `keyring_edit_lock -> store` so preference updates never overlap removal
        // Step 1 or emit `AccountUpdated` after `AccountRemoved`.
        let edit_guard = Arc::clone(&self.keyring_edit_lock).lock_owned().await;
        self.ensure_not_fenced(account_id)?;
        let store_guard = Arc::clone(&self.store).lock_owned().await;
        if store_guard.as_ref().is_none() {
            return Err(CoreError::Runtime {
                op: "update_account_preferences",
                reason: "core_shut_down",
            });
        }

        // Run SQLite commit and event delivery in an uncancelled task so dropping the future
        // mid-commit still delivers AccountUpdated and SnapshotChanged.
        let acct_id = account_id.clone();
        let control_tx = self.control_tx.clone();
        let refresh_tx = self.refresh_tx.clone();
        let sync_supervisor = Arc::clone(&self.sync_supervisor);
        let reload_behavior = match &update {
            AccountPreferenceUpdate::SetSyncInterval { sync_interval } => {
                Some(*sync_interval != crate::domain::SyncInterval::Manual)
            }
            AccountPreferenceUpdate::SetFolderMapping { .. } => Some(true),
            _ => None,
        };
        let commit_task = tokio::spawn(async move {
            let _edit_guard = edit_guard;
            let db_result = match store_guard.as_ref() {
                Some(store) => {
                    store
                        .apply_account_preference_update(&acct_id, update)
                        .await
                }
                None => Err(CoreError::Runtime {
                    op: "update_account_preferences",
                    reason: "core_shut_down",
                }),
            };
            drop(store_guard);

            let summary = db_result?;
            tracing::info!(
                target: "mail_core::accounts",
                account_id = %acct_id,
                "account_preferences_updated"
            );
            if let Some(sync_now) = reload_behavior {
                sync_supervisor.reload_account(&acct_id, sync_now).await;
            }
            let _ = control_tx.send(CoreEvent::AccountUpdated(acct_id));
            let _ = refresh_tx.send(RefreshSignal::SnapshotChanged);
            Ok(summary)
        });

        commit_task.await.map_err(|_| CoreError::Runtime {
            op: "update_account_preferences",
            reason: "commit_task_panicked",
        })?
    }

    /// Returns exact counts of unsent local drafts and non-sent outbox items for `account_id`
    /// without mutating SQLite, credentials, or local blob directories.
    pub async fn inspect_account_removal(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountRemovalInspection, CoreError> {
        self.ensure_not_fenced(account_id)?;
        let acct_id = account_id.clone();
        self.read_pool
            .read("inspect_account_removal", move |conn| {
                crate::store::inspect_account_removal_sync(conn, &acct_id)
            })
            .await?
            .ok_or(CoreError::Validation("Account not found"))
    }

    /// Executes the strict 5-step `AD-3` two-phase account removal barrier inside an uncancelled
    /// task serialized under `keyring_edit_lock` (preserving lock order `keyring_edit_lock -> store`):
    /// 1. Fence new commands for `account_id` and await `AccountRemovalHook::stop_and_drop_account`.
    /// 2. Atomically `DELETE FROM accounts` inside `BEGIN IMMEDIATE` (+ reassign default account).
    ///    If Step 2 fails, unfence `account_id`, invoke `resume_account`, and skip Steps 3-5.
    /// 3. Delete both `imap_pass` and `smtp_pass` from `CredentialStore` (`NoEntry` = idempotent ok).
    /// 4. Purge `{blobs,draft_blobs,outbox_blobs}/<account_id>/` via junction-safe `purge_account_blobs`.
    /// 5. Emit lossless `CoreEvent::AccountRemoved(account_id)` and coalesced `SnapshotChanged`.
    pub async fn confirm_remove_account(&self, account_id: &AccountId) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "confirm_remove_account",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let edit_guard = Arc::clone(&self.keyring_edit_lock).lock_owned().await;
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "confirm_remove_account",
                reason: "core_shut_down",
            });
        }

        let acct_check = account_id.clone();
        let exists = self
            .read_pool
            .read("confirm_remove_account_lookup", move |conn| {
                crate::store::load_account_summary_sync(conn, &acct_check)
            })
            .await?
            .is_some();
        if !exists {
            return Err(CoreError::Validation("Account not found"));
        }

        let fence_guard =
            AccountFenceGuard::try_acquire(Arc::clone(&self.fenced_accounts), account_id.clone())?;

        let acct_id = account_id.clone();
        let store = Arc::clone(&self.store);
        let credentials = Arc::clone(&self.credentials);
        let paths = self.paths.clone();
        let removal_hook = Arc::clone(&self.removal_hook);
        let sync_supervisor = Arc::clone(&self.sync_supervisor);
        let outbox_supervisor = Arc::clone(&self.outbox_supervisor);
        let control_tx = self.control_tx.clone();
        let refresh_tx = self.refresh_tx.clone();

        // Run Steps 1-5 in an uncancelled task holding `keyring_edit_lock` so mid-removal caller
        // cancellation or concurrent shutdown cannot leave orphaned secrets or miss AccountRemoved.
        let removal_task = tokio::spawn(async move {
            let _edit_guard = edit_guard;

            // Step 1: Fence is active; cancel/join workers and drop pooled transports.
            sync_supervisor.stop_and_join_account(&acct_id).await;
            outbox_supervisor.stop_and_join_account(&acct_id).await;
            removal_hook.stop_and_drop_account(&acct_id).await;

            // Step 2: Atomic SQLite DELETE FROM accounts (`ON DELETE CASCADE`) + default reassignment.
            let delete_res = {
                let store_guard = store.lock().await;
                match store_guard.as_ref() {
                    Some(sqlite_store) => sqlite_store.delete_account(&acct_id).await,
                    None => {
                        return Err(CoreError::Runtime {
                            op: "confirm_remove_account",
                            reason: "core_shut_down",
                        });
                    }
                }
            };
            if let Err(db_err) = delete_res {
                drop(fence_guard);
                sync_supervisor.ensure_worker(acct_id.clone()).await;
                outbox_supervisor.resume_account(&acct_id).await;
                removal_hook.resume_account(&acct_id).await;
                return Err(db_err);
            }

            // Step 3: Delete both credential slots (NoEntry = idempotent ok; attempt both even if first fails).
            let creds_for_del = Arc::clone(&credentials);
            let acct_for_creds = acct_id.clone();
            let cred_results = tokio::task::spawn_blocking(move || {
                let imap_res = creds_for_del.delete(&acct_for_creds, CredentialSlot::ImapPass);
                let smtp_res = creds_for_del.delete(&acct_for_creds, CredentialSlot::SmtpPass);
                (imap_res, smtp_res)
            })
            .await;
            match cred_results {
                Ok((imap_res, smtp_res)) => {
                    if let Err(err) = imap_res {
                        tracing::warn!(
                            target: "mail_core::accounts",
                            account_id = %acct_id,
                            slot = CredentialSlot::ImapPass.as_slot_str(),
                            error = %err,
                            "account_removal_credential_delete_failed"
                        );
                    }
                    if let Err(err) = smtp_res {
                        tracing::warn!(
                            target: "mail_core::accounts",
                            account_id = %acct_id,
                            slot = CredentialSlot::SmtpPass.as_slot_str(),
                            error = %err,
                            "account_removal_credential_delete_failed"
                        );
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        target: "mail_core::accounts",
                        account_id = %acct_id,
                        "account_removal_credential_task_panicked"
                    );
                }
            }

            // Step 4: Junction-safe per-account blob purge across blobs, draft_blobs, and outbox_blobs.
            let acct_for_blobs = acct_id.clone();
            let blob_res =
                tokio::task::spawn_blocking(move || paths.purge_account_blobs(&acct_for_blobs))
                    .await;
            match blob_res {
                Ok(Ok(report)) => {
                    if report.skipped_locked > 0 || report.skipped_reparse_points > 0 {
                        tracing::warn!(
                            target: "mail_core::accounts",
                            account_id = %acct_id,
                            skipped_locked = report.skipped_locked,
                            skipped_reparse_points = report.skipped_reparse_points,
                            "account_removal_blob_purge_partial"
                        );
                    }
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        target: "mail_core::accounts",
                        account_id = %acct_id,
                        error = %err,
                        "account_removal_blob_purge_failed"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        target: "mail_core::accounts",
                        account_id = %acct_id,
                        "account_removal_blob_purge_task_panicked"
                    );
                }
            }

            // Step 5: Emit lossless CoreEvent::AccountRemoved and coalesced SnapshotChanged.
            tracing::info!(
                target: "mail_core::accounts",
                account_id = %acct_id,
                "account_removed"
            );
            let _ = control_tx.send(CoreEvent::AccountRemoved(acct_id));
            let _ = refresh_tx.send(RefreshSignal::SnapshotChanged);
            drop(fence_guard);
            Ok(())
        });

        removal_task.await.map_err(|_| CoreError::Runtime {
            op: "confirm_remove_account",
            reason: "removal_task_panicked",
        })?
    }
}
