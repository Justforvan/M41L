//! Asynchronous `CoreHandle` coordinating UI requests, lossless control events, and coalesced refreshes.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, OwnedMutexGuard, broadcast, mpsc};

use crate::credentials::{CredentialSlot, CredentialStore, SecretString, WindowsCredentialStore};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AccountRemovalInspection, AccountSummary,
    AddAccountRequest, AppSnapshot, SenderIdentityId, SyncInterval, UpdateAccountConnectionRequest,
    validate_account_request, validate_sender_identity_input,
    validate_update_account_connection_request,
};
use crate::error::CoreError;
use crate::net::{
    BoxFuture, ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend,
};
use crate::presets::preset_for;
use crate::storage_paths::AppPaths;
use crate::store::{NewAccountRecord, ReadPool, SqliteStore, UpdateAccountConnectionRecord};

/// Lossless control events delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    SnapshotReady,
    AccountUpdated(AccountId),
    AccountRemoved(AccountId),
}

/// Coalesced refresh signals delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSignal {
    SnapshotChanged,
}

/// Lifecycle hook invoked during Step 1 of `AD-3` account removal to cancel/join per-account
/// workers and drop pooled transports before deleting SQLite state and OS credentials.
pub trait AccountRemovalHook: Send + Sync {
    fn stop_and_drop_account<'a>(&'a self, account_id: &'a AccountId) -> BoxFuture<'a, ()>;
}

/// Default no-op removal hook used before Epics 2/4 attach sync and outbox workers.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAccountRemovalHook;

impl AccountRemovalHook for NoopAccountRemovalHook {
    fn stop_and_drop_account<'a>(&'a self, _account_id: &'a AccountId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// RAII guard removing `account_id` from `fenced_accounts` when removal finishes or aborts.
struct AccountFenceGuard {
    fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
    account_id: AccountId,
}

impl AccountFenceGuard {
    fn try_acquire(
        fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
        account_id: AccountId,
    ) -> Result<Self, CoreError> {
        let mut guard = fenced_accounts.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(account_id.clone()) {
            return Err(CoreError::Validation("Account removal in progress"));
        }
        drop(guard);
        Ok(Self {
            fenced_accounts,
            account_id,
        })
    }
}

impl Drop for AccountFenceGuard {
    fn drop(&mut self) {
        let mut guard = self
            .fenced_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.account_id);
    }
}

/// Per-slot keyring restoration plan (`None` = untouched, `Some(None)` = delete, `Some(Some(s))` = restore).
#[derive(Clone)]
struct SlotRestore {
    imap: Option<Option<SecretString>>,
    smtp: Option<Option<SecretString>>,
}

impl SlotRestore {
    fn delete_both() -> Self {
        Self {
            imap: Some(None),
            smtp: Some(None),
        }
    }

    fn restore_slot(
        creds: &dyn CredentialStore,
        account_id: &AccountId,
        slot: CredentialSlot,
        target: &Option<Option<SecretString>>,
    ) {
        if let Some(prev) = target {
            match prev {
                Some(secret) => {
                    let _ = creds.set(account_id, slot, secret);
                }
                None => {
                    let _ = creds.delete(account_id, slot);
                }
            }
        }
    }

    fn apply(&self, creds: &dyn CredentialStore, account_id: &AccountId) {
        Self::restore_slot(creds, account_id, CredentialSlot::ImapPass, &self.imap);
        Self::restore_slot(creds, account_id, CredentialSlot::SmtpPass, &self.smtp);
    }
}

fn snapshot_slot(
    creds: &dyn CredentialStore,
    account_id: &AccountId,
    slot: CredentialSlot,
) -> Result<Option<SecretString>, CoreError> {
    match creds.get(account_id, slot) {
        Ok(secret) => Ok(Some(secret)),
        Err(CoreError::MissingCredentials { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Serializes keyring writes against drop-triggered rollback restores on cancellation.
struct KeyringWriteSync {
    cancelled: AtomicBool,
    op_lock: StdMutex<()>,
}

impl KeyringWriteSync {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            op_lock: StdMutex::new(()),
        }
    }
}

/// Best-effort rollback guard restoring prior keyring slots if an async write is cancelled before commit dispatch.
struct KeyringRollbackGuard {
    credentials: Arc<dyn CredentialStore>,
    account_id: AccountId,
    write_sync: Arc<KeyringWriteSync>,
    restore: SlotRestore,
    edit_guard: Option<OwnedMutexGuard<()>>,
    armed: bool,
}

impl KeyringRollbackGuard {
    fn new(
        credentials: Arc<dyn CredentialStore>,
        account_id: AccountId,
        write_sync: Arc<KeyringWriteSync>,
        restore: SlotRestore,
        edit_guard: Option<OwnedMutexGuard<()>>,
    ) -> Self {
        Self {
            credentials,
            account_id,
            write_sync,
            restore,
            edit_guard,
            armed: true,
        }
    }

    fn disarm(&mut self) -> Option<OwnedMutexGuard<()>> {
        self.armed = false;
        self.edit_guard.take()
    }
}

impl Drop for KeyringRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.write_sync.cancelled.store(true, Ordering::SeqCst);
        let creds = Arc::clone(&self.credentials);
        let account_id = self.account_id.clone();
        let write_sync = Arc::clone(&self.write_sync);
        let restore = self.restore.clone();
        let edit_guard = self.edit_guard.take();
        let cleanup = move || {
            let _op = write_sync.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            restore.apply(&*creds, &account_id);
            drop(edit_guard);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

/// Async handle bridging `mail-ui` MVU messages with local SQLite storage, keyring, and TLS verifiers.
pub struct CoreHandle {
    paths: AppPaths,
    read_pool: ReadPool,
    store: Arc<Mutex<Option<SqliteStore>>>,
    keyring_edit_lock: Arc<Mutex<()>>,
    fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
    removal_hook: Arc<dyn AccountRemovalHook>,
    shut_down: AtomicBool,
    credentials: Arc<dyn CredentialStore>,
    imap: Arc<dyn ImapBackend>,
    smtp: Arc<dyn SmtpBackend>,
    control_tx: mpsc::UnboundedSender<CoreEvent>,
    control_rx: Mutex<Option<mpsc::UnboundedReceiver<CoreEvent>>>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
}

impl CoreHandle {
    /// Boots the local SQLite store with real Windows Credential Manager and Rustls/Lettre ports.
    pub async fn boot(paths: AppPaths) -> Result<Self, CoreError> {
        let credentials = Arc::new(WindowsCredentialStore::new()?);
        let imap = Arc::new(RustlsImapBackend::default());
        let smtp = Arc::new(LettreSmtpBackend::default());
        Self::boot_with_ports(paths, credentials, imap, smtp).await
    }

    /// Boots `CoreHandle` with caller-supplied ports for deterministic tests without OS/network side effects.
    pub async fn boot_with_ports(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        smtp: Arc<dyn SmtpBackend>,
    ) -> Result<Self, CoreError> {
        Self::boot_with_ports_and_hook(
            paths,
            credentials,
            imap,
            smtp,
            Arc::new(NoopAccountRemovalHook),
        )
        .await
    }

    /// Boots `CoreHandle` with caller-supplied ports and an `AccountRemovalHook` for lifecycle barriers.
    pub async fn boot_with_ports_and_hook(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        smtp: Arc<dyn SmtpBackend>,
        removal_hook: Arc<dyn AccountRemovalHook>,
    ) -> Result<Self, CoreError> {
        let store = SqliteStore::open(paths.clone()).await?;
        let _ = paths.purge_tmp_dir()?;
        let read_pool = store.read_pool().clone();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (refresh_tx, _) = broadcast::channel(64);
        let _ = control_tx.send(CoreEvent::SnapshotReady);

        Ok(Self {
            paths,
            read_pool,
            store: Arc::new(Mutex::new(Some(store))),
            keyring_edit_lock: Arc::new(Mutex::new(())),
            fenced_accounts: Arc::new(StdMutex::new(HashSet::new())),
            removal_hook,
            shut_down: AtomicBool::new(false),
            credentials,
            imap,
            smtp,
            control_tx,
            control_rx: Mutex::new(Some(control_rx)),
            refresh_tx,
        })
    }

    fn ensure_not_fenced(&self, account_id: &AccountId) -> Result<(), CoreError> {
        let guard = self
            .fenced_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains(account_id) {
            return Err(CoreError::Validation("Account removal in progress"));
        }
        Ok(())
    }

    /// Returns the resolved storage paths owned by this core instance.
    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    /// Queries the current UI snapshot on the read-only SQLite pool.
    pub async fn snapshot(&self) -> Result<AppSnapshot, CoreError> {
        self.read_pool
            .read("core_snapshot", crate::store::load_snapshot_sync)
            .await
    }

    /// Validates input, verifies live encrypted IMAP + SMTP connections, stores secrets in the
    /// keyring with partial rollback, commits SQLite atomically (rolling back keyring on DB failure
    /// or future cancellation), and notifies UI subscribers.
    pub async fn add_account(&self, req: AddAccountRequest) -> Result<AccountSummary, CoreError> {
        validate_account_request(&req)?;

        let display_name = req.display_name.trim().to_owned();
        let from_email = req.from_email.trim().to_owned();
        let imap_host = req.imap_host.trim().to_owned();
        let imap_username = req.imap_username.trim().to_owned();
        let smtp_host = req.smtp_host.trim().to_owned();
        let smtp_username = req.smtp_username.trim().to_owned();
        let preset = preset_for(req.provider_kind);

        let imap_params = ConnectionParams {
            host: imap_host.clone(),
            port: req.imap_port,
            tls_mode: req.imap_tls_mode,
            username: imap_username.clone(),
            password: req.imap_password.clone(),
        };
        self.imap.verify_connection(&imap_params).await?;

        let smtp_params = ConnectionParams {
            host: smtp_host.clone(),
            port: req.smtp_port,
            tls_mode: req.smtp_tls_mode,
            username: smtp_username.clone(),
            password: req.smtp_password.clone(),
        };
        self.smtp.verify_connection(&smtp_params).await?;

        let account_id = AccountId::new_v7();
        let identity_id = SenderIdentityId::new_v7();

        // Arm rollback guard before writing secrets so mid-write cancellation never leaves orphaned slots.
        let write_sync = Arc::new(KeyringWriteSync::new());
        let mut keyring_guard = KeyringRollbackGuard::new(
            Arc::clone(&self.credentials),
            account_id.clone(),
            Arc::clone(&write_sync),
            SlotRestore::delete_both(),
            None,
        );

        let creds_for_write = Arc::clone(&self.credentials);
        let acct_for_write = account_id.clone();
        let write_sync_for_write = Arc::clone(&write_sync);
        let imap_pass = req.imap_password.clone();
        let smtp_pass = req.smtp_password.clone();
        let keyring_res = tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
            let _op = write_sync_for_write
                .op_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                return Err(CoreError::Runtime {
                    op: "add_account_keyring",
                    reason: "cancelled",
                });
            }
            creds_for_write.set(&acct_for_write, CredentialSlot::ImapPass, &imap_pass)?;
            if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                let _ = creds_for_write.delete(&acct_for_write, CredentialSlot::ImapPass);
                return Err(CoreError::Runtime {
                    op: "add_account_keyring",
                    reason: "cancelled",
                });
            }
            if let Err(err) =
                creds_for_write.set(&acct_for_write, CredentialSlot::SmtpPass, &smtp_pass)
            {
                let _ = creds_for_write.delete(&acct_for_write, CredentialSlot::ImapPass);
                return Err(err);
            }
            Ok(())
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "add_account_keyring",
            reason: "keyring_task_panicked",
        })?;

        if let Err(err) = keyring_res {
            keyring_guard.disarm();
            return Err(err);
        }

        let record = NewAccountRecord {
            account_id: account_id.clone(),
            default_identity_id: identity_id,
            display_name: display_name.clone(),
            identity_display_name: display_name,
            from_email,
            provider_kind: req.provider_kind,
            imap_host,
            imap_port: req.imap_port,
            imap_tls_mode: req.imap_tls_mode,
            imap_username,
            smtp_host,
            smtp_port: req.smtp_port,
            smtp_tls_mode: req.smtp_tls_mode,
            smtp_username,
            auto_saves_sent: preset.auto_saves_sent,
            envelope_from_mode: preset.envelope_from_mode,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        };

        let store_guard = Arc::clone(&self.store).lock_owned().await;
        if store_guard.as_ref().is_none() {
            drop(store_guard);
            keyring_guard.disarm();
            let creds_for_rollback = Arc::clone(&self.credentials);
            let acct_for_rollback = account_id;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = creds_for_rollback.delete(&acct_for_rollback, CredentialSlot::ImapPass);
                let _ = creds_for_rollback.delete(&acct_for_rollback, CredentialSlot::SmtpPass);
            })
            .await;
            return Err(CoreError::Runtime {
                op: "add_account",
                reason: "core_shut_down",
            });
        }

        // Run SQLite commit and keyring reconciliation in an uncancelled task so dropping add_account
        // mid-commit cannot delete credentials for an account that SQLite finishes committing.
        keyring_guard.disarm();
        let creds_for_commit = Arc::clone(&self.credentials);
        let refresh_tx = self.refresh_tx.clone();
        let provider_kind = req.provider_kind;
        let commit_task = tokio::spawn(async move {
            let db_result = match store_guard.as_ref() {
                Some(store) => store.insert_account_with_default_identity(record).await,
                None => Err(CoreError::Runtime {
                    op: "add_account",
                    reason: "core_shut_down",
                }),
            };
            drop(store_guard);

            match db_result {
                Ok(summary) => {
                    tracing::info!(
                        target: "mail_core::accounts",
                        account_id = %account_id,
                        provider = provider_kind.as_db_str(),
                        "account_added"
                    );
                    let _ = refresh_tx.send(RefreshSignal::SnapshotChanged);
                    Ok(summary)
                }
                Err(db_err) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = creds_for_commit.delete(&account_id, CredentialSlot::ImapPass);
                        let _ = creds_for_commit.delete(&account_id, CredentialSlot::SmtpPass);
                    })
                    .await;
                    Err(db_err)
                }
            }
        });

        commit_task.await.map_err(|_| CoreError::Runtime {
            op: "add_account",
            reason: "commit_task_panicked",
        })?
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
        let (verify_imap_pass, verify_smtp_pass) = match (new_imap_pass.clone(), new_smtp_pass.clone()) {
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
        let commit_task = tokio::spawn(async move {
            let _edit_guard = edit_guard;
            let db_result = match store_guard.as_ref() {
                Some(store) => store.apply_account_preference_update(&acct_id, update).await,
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
    ///    If Step 2 fails, unfence `account_id` and return `Err` without running Steps 3–5.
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
        let control_tx = self.control_tx.clone();
        let refresh_tx = self.refresh_tx.clone();

        // Run Steps 1-5 in an uncancelled task holding `keyring_edit_lock` so mid-removal caller
        // cancellation or concurrent shutdown cannot leave orphaned secrets or miss AccountRemoved.
        let removal_task = tokio::spawn(async move {
            let _edit_guard = edit_guard;
            let _fence_guard = fence_guard;

            // Step 1: Fence is active; cancel/join workers and drop pooled transports.
            removal_hook.stop_and_drop_account(&acct_id).await;

            // Step 2: Atomic SQLite DELETE FROM accounts (`ON DELETE CASCADE`) + default reassignment.
            {
                let store_guard = store.lock().await;
                match store_guard.as_ref() {
                    Some(sqlite_store) => sqlite_store.delete_account(&acct_id).await?,
                    None => {
                        return Err(CoreError::Runtime {
                            op: "confirm_remove_account",
                            reason: "core_shut_down",
                        });
                    }
                }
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
            Ok(())
        });

        removal_task.await.map_err(|_| CoreError::Runtime {
            op: "confirm_remove_account",
            reason: "removal_task_panicked",
        })?
    }

    /// Claims the lossless control-event receiver for the UI subscription.
    pub async fn take_control_receiver(&self) -> Option<mpsc::UnboundedReceiver<CoreEvent>> {
        self.control_rx.lock().await.take()
    }

    /// Subscribes to coalesced refresh notifications.
    pub fn subscribe_refresh(&self) -> broadcast::Receiver<RefreshSignal> {
        self.refresh_tx.subscribe()
    }

    /// Emits a coalesced refresh signal to active UI subscribers.
    pub fn notify_refresh(&self, signal: RefreshSignal) {
        let _ = self.refresh_tx.send(signal);
    }

    /// Gracefully checkpoints SQLite WAL (`TRUNCATE`), closes handles, and cleans `tmp/`.
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        let _edit_lock = self.keyring_edit_lock.lock().await;
        let mut guard = self.store.lock().await;
        self.shut_down.store(true, Ordering::SeqCst);
        let _ = self.control_tx.is_closed();
        match guard.take() {
            Some(store) => store.shutdown().await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use rusqlite::Connection as SyncConnection;

    use super::{CoreEvent, CoreHandle, RefreshSignal};
    use crate::credentials::{
        CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString,
    };
    use crate::domain::{
        AccountId, AccountPreferenceUpdate, AddAccountRequest, EnvelopeFromMode, ProviderKind,
        SenderIdentityId, TlsMode, UpdateAccountConnectionRequest,
    };
    use crate::error::{CoreError, StorageErrorKind};
    use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use crate::storage_paths::AppPaths;

    struct StubImap {
        recorded: StdMutex<Vec<ConnectionParams>>,
        result: StdMutex<Result<(), CoreError>>,
    }

    impl StubImap {
        fn ok() -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: StdMutex::new(Ok(())),
            }
        }

        fn err(err: CoreError) -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: StdMutex::new(Err(err)),
            }
        }

        fn set_result(&self, res: Result<(), CoreError>) {
            *self.result.lock().expect("lock") = res;
        }

        fn clear_calls(&self) {
            self.recorded.lock().expect("lock").clear();
        }

        fn calls(&self) -> Vec<ConnectionParams> {
            self.recorded.lock().expect("lock").clone()
        }
    }

    impl ImapBackend for StubImap {
        fn verify_connection<'a>(
            &'a self,
            params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            self.recorded.lock().expect("lock").push(params.clone());
            let res = self.result.lock().expect("lock").clone();
            Box::pin(async move { res })
        }
    }

    struct StubSmtp {
        recorded: StdMutex<Vec<ConnectionParams>>,
        result: StdMutex<Result<(), CoreError>>,
    }

    impl StubSmtp {
        fn ok() -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: StdMutex::new(Ok(())),
            }
        }

        fn err(err: CoreError) -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: StdMutex::new(Err(err)),
            }
        }

        fn set_result(&self, res: Result<(), CoreError>) {
            *self.result.lock().expect("lock") = res;
        }

        fn clear_calls(&self) {
            self.recorded.lock().expect("lock").clear();
        }

        fn calls(&self) -> Vec<ConnectionParams> {
            self.recorded.lock().expect("lock").clone()
        }
    }

    impl SmtpBackend for StubSmtp {
        fn verify_connection<'a>(
            &'a self,
            params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            self.recorded.lock().expect("lock").push(params.clone());
            let res = self.result.lock().expect("lock").clone();
            Box::pin(async move { res })
        }
    }

    fn valid_icloud_request() -> AddAccountRequest {
        AddAccountRequest {
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("  M41  "),
            from_email: String::from(" hello@m41domain.example "),
            imap_host: String::from(" imap.mail.me.com "),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from(" alice "),
            imap_password: SecretString::new("abcd-efgh-ijkl-mnop"),
            smtp_host: String::from(" smtp.mail.me.com "),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from(" alice@icloud.com "),
            smtp_password: SecretString::new("abcd-efgh-ijkl-mnop"),
        }
    }

    #[tokio::test]
    async fn boot_purges_stale_tmp_entries_and_concurrent_shutdown_completes_cleanly() {
        let root = std::env::temp_dir().join(format!("m41l-service-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        paths.ensure_protected_dirs().expect("ensure dirs");

        let stale = paths.tmp_dir().join("crash-leftover.html");
        std::fs::write(&stale, b"<html>stale</html>").expect("seed stale tmp");

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                Arc::new(InMemoryCredentialStore::new()),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot core"),
        );
        assert!(!stale.exists(), "boot must purge stale tmp/ files");

        let (res_a, res_b) = tokio::join!(core.shutdown(), core.shutdown());
        assert!(res_a.is_ok(), "first shutdown failed: {res_a:?}");
        assert!(res_b.is_ok(), "second shutdown failed: {res_b:?}");

        let wal_path = paths.root().join("m41.db-wal");
        if wal_path.exists() {
            assert_eq!(std::fs::metadata(&wal_path).expect("wal meta").len(), 0);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn validation_failure_blocks_network_keyring_and_db_writes() {
        let root = std::env::temp_dir().join(format!("m41l-val-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap = Arc::new(StubImap::ok());
        let smtp = Arc::new(StubSmtp::ok());

        let core = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot");

        let mut req = valid_icloud_request();
        req.smtp_username = String::from("alice");
        let err = core.add_account(req).await.expect_err("must fail validation");
        assert_eq!(
            err,
            CoreError::Validation("iCloud SMTP username must end with @icloud.com")
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());
        assert!(creds.is_empty());
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn imap_or_smtp_auth_failure_leaves_keyring_and_sqlite_untouched() {
        let root = std::env::temp_dir().join(format!("m41l-auth-fail-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let imap_err = CoreError::AuthRejected {
            host: String::from("imap.mail.me.com"),
            port: 993,
        };
        let smtp = Arc::new(StubSmtp::ok());
        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::err(imap_err.clone())),
            smtp.clone(),
        )
        .await
        .expect("boot");

        let res = core.add_account(valid_icloud_request()).await.expect_err("imap fail");
        assert_eq!(res, imap_err);
        assert!(smtp.calls().is_empty());
        assert!(creds.is_empty());
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());
        core.shutdown().await.expect("shutdown");

        let smtp_err = CoreError::AuthRejected {
            host: String::from("smtp.mail.me.com"),
            port: 587,
        };
        let core2 = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::err(smtp_err.clone())),
        )
        .await
        .expect("boot2");

        let res2 = core2.add_account(valid_icloud_request()).await.expect_err("smtp fail");
        assert_eq!(res2, smtp_err);
        assert!(creds.is_empty());
        assert!(core2.snapshot().await.expect("snap").accounts.is_empty());

        core2.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn keyring_partial_write_failure_rolls_back_imap_slot_and_skips_sqlite() {
        let root = std::env::temp_dir().join(format!("m41l-cred-rb-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        creds.fail_writes_for(Some(CredentialSlot::SmtpPass));

        let core = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");

        let err = core
            .add_account(valid_icloud_request())
            .await
            .expect_err("smtp_pass write must fail");
        assert_eq!(
            err,
            CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            }
        );
        assert!(creds.is_empty(), "imap_pass must be rolled back on smtp_pass failure");
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sqlite_commit_failure_on_sender_identities_rolls_back_accounts_and_keyring() {
        let root = std::env::temp_dir().join(format!("m41l-db-rb-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");

        // Trigger failure AFTER `accounts` insert, on `sender_identities`, to verify full transaction atomicity.
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db for trigger");
            conn.execute_batch(
                "CREATE TRIGGER fail_identity_insert BEFORE INSERT ON sender_identities
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated identity failure');
                 END;",
            )
            .expect("install trigger");
        }

        let err = core
            .add_account(valid_icloud_request())
            .await
            .expect_err("db commit must fail");
        assert_eq!(
            err,
            CoreError::Storage {
                op: "insert_account_with_default_identity",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        assert!(
            creds.is_empty(),
            "both imap_pass and smtp_pass must be deleted when SQLite commit fails"
        );

        let conn = SyncConnection::open(paths.db_path()).expect("open db to verify rollback");
        let acct_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))
            .expect("count accounts");
        let ident_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sender_identities", [], |r| r.get(0))
            .expect("count identities");
        let default_acct: Option<String> = conn
            .query_row("SELECT default_account_id FROM app_settings WHERE id = 1", [], |r| {
                r.get(0)
            })
            .expect("default_account_id");
        drop(conn);

        assert_eq!(acct_count, 0, "accounts insert must roll back atomically");
        assert_eq!(ident_count, 0, "sender_identities must remain empty");
        assert!(default_acct.is_none(), "default_account_id must remain NULL");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancelled_add_account_rolls_back_keyring_slots_on_drop() {
        let root = std::env::temp_dir().join(format!("m41l-cancel-rb-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        // Hold the core store mutex so add_account writes keyring slots and then suspends before SQLite commit.
        let store_lock = core.store.lock().await;
        let core_bg = Arc::clone(&core);
        let handle = tokio::spawn(async move { core_bg.add_account(valid_icloud_request()).await });

        // Wait until both keyring slots have been written by the in-flight task.
        for _ in 0..100 {
            if creds.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(creds.len(), 2, "keyring slots should be written before cancellation");

        // Abort the future while suspended on self.store.lock().await; KeyringRollbackGuard::drop must clean up.
        handle.abort();
        let _ = handle.await;
        drop(store_lock);

        for _ in 0..100 {
            if creds.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            creds.is_empty(),
            "dropping cancelled add_account future must roll back both keyring slots"
        );
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mid_write_cancellation_does_not_leave_orphaned_keyring_slots() {
        let root = std::env::temp_dir().join(format!("m41l-cancel-midwrite-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        struct BlockingFirstWriteStore {
            inner: InMemoryCredentialStore,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            set_returned: Arc<AtomicBool>,
        }

        impl CredentialStore for BlockingFirstWriteStore {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                if slot == CredentialSlot::ImapPass {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let res = self.inner.set(account_id, slot, secret);
                if slot == CredentialSlot::ImapPass {
                    self.set_returned.store(true, Ordering::SeqCst);
                }
                res
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let set_returned = Arc::new(AtomicBool::new(false));
        let creds = Arc::new(BlockingFirstWriteStore {
            inner: InMemoryCredentialStore::new(),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            set_returned: Arc::clone(&set_returned),
        });

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        let core_bg = Arc::clone(&core);
        let handle = tokio::spawn(async move { core_bg.add_account(valid_icloud_request()).await });

        for _ in 0..100 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst), "ImapPass write should have started");

        // Abort while set(ImapPass) is blocked mid-execution, then let the blocking thread finish.
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.store(true, Ordering::SeqCst);

        for _ in 0..100 {
            if set_returned.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(set_returned.load(Ordering::SeqCst), "ImapPass write should have completed");

        for _ in 0..100 {
            if creds.inner.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            creds.inner.is_empty(),
            "mid-write cancellation must leave zero orphaned keyring slots"
        );
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mid_commit_cancellation_preserves_credentials_for_committed_account() {
        let root = std::env::temp_dir().join(format!("m41l-cancel-commit-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        // Hold an external SQLite write lock so insert_account_with_default_identity blocks in BEGIN IMMEDIATE.
        let lock_conn = SyncConnection::open(paths.db_path()).expect("open lock conn");
        lock_conn
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold external write lock");

        let core_bg = Arc::clone(&core);
        let handle = tokio::spawn(async move { core_bg.add_account(valid_icloud_request()).await });

        // Wait until add_account has written keyring slots and acquired core.store to dispatch SQLite commit.
        for _ in 0..100 {
            if creds.len() == 2 && core.store.try_lock().is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(creds.len(), 2);
        assert!(core.store.try_lock().is_err(), "commit task should hold store lock");

        // Abort caller future while SQLite commit is in flight, then release the external SQLite lock.
        handle.abort();
        let _ = handle.await;
        lock_conn.execute_batch("ROLLBACK;").expect("release lock");
        drop(lock_conn);

        // Wait for the uncancelled commit task to finish and release core.store.
        let _guard = core.store.lock().await;
        drop(_guard);

        let snap = core.snapshot().await.expect("snap");
        assert_eq!(snap.accounts.len(), 1, "SQLite commit should complete cleanly");
        let acct_id = &snap.accounts[0].account_id;
        assert_eq!(creds.len(), 2, "committed account must keep both keyring slots");
        assert!(creds.get(acct_id, CredentialSlot::ImapPass).is_ok());
        assert!(creds.get(acct_id, CredentialSlot::SmtpPass).is_ok());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn add_account_persists_trimmed_fields_default_identity_settings_keyring_and_emits_refresh()
    {
        let root = std::env::temp_dir().join(format!("m41l-add-ok-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap = Arc::new(StubImap::ok());
        let smtp = Arc::new(StubSmtp::ok());

        let core = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot");
        let mut refresh_rx = core.subscribe_refresh();

        let summary = core
            .add_account(valid_icloud_request())
            .await
            .expect("add account");

        // Verify trimmed ConnectionParams reached IMAP and SMTP verifiers.
        let imap_calls = imap.calls();
        assert_eq!(imap_calls.len(), 1);
        assert_eq!(imap_calls[0].host, "imap.mail.me.com");
        assert_eq!(imap_calls[0].port, 993);
        assert_eq!(imap_calls[0].tls_mode, TlsMode::ImplicitTls);
        assert_eq!(imap_calls[0].username, "alice");
        assert_eq!(imap_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");

        let smtp_calls = smtp.calls();
        assert_eq!(smtp_calls.len(), 1);
        assert_eq!(smtp_calls[0].host, "smtp.mail.me.com");
        assert_eq!(smtp_calls[0].port, 587);
        assert_eq!(smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(smtp_calls[0].username, "alice@icloud.com");
        assert_eq!(smtp_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");

        // Verify trimmed persisted summary fields.
        assert_eq!(summary.display_name, "M41");
        assert_eq!(summary.provider_kind, ProviderKind::ICloud);
        assert_eq!(summary.imap_host, "imap.mail.me.com");
        assert_eq!(summary.imap_port, 993);
        assert_eq!(summary.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(summary.imap_username, "alice");
        assert_eq!(summary.smtp_host, "smtp.mail.me.com");
        assert_eq!(summary.smtp_port, 587);
        assert_eq!(summary.smtp_tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(summary.smtp_username, "alice@icloud.com");
        assert!(summary.auto_saves_sent);
        assert_eq!(summary.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert_eq!(summary.sender_identities.len(), 1);
        assert!(summary.sender_identities[0].is_default);
        assert_eq!(summary.sender_identities[0].display_name, "M41");
        assert_eq!(
            summary.sender_identities[0].email_address,
            "hello@m41domain.example"
        );

        let sig = refresh_rx.recv().await.expect("refresh signal");
        assert_eq!(sig, RefreshSignal::SnapshotChanged);

        assert_eq!(creds.len(), 2);
        assert_eq!(
            creds
                .get(&summary.account_id, CredentialSlot::ImapPass)
                .expect("imap_pass")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&summary.account_id, CredentialSlot::SmtpPass)
                .expect("smtp_pass")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );

        let snap = core.snapshot().await.expect("snapshot");
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.accounts[0], summary);
        assert_eq!(snap.settings.default_account_id, Some(summary.account_id.clone()));

        let second_req = AddAccountRequest {
            provider_kind: ProviderKind::Fastmail,
            display_name: String::from("Work"),
            from_email: String::from("work@fastmail.example"),
            imap_host: String::from("imap.fastmail.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("work@fastmail.example"),
            imap_password: SecretString::new("fast-pass"),
            smtp_host: String::from("smtp.fastmail.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("work@fastmail.example"),
            smtp_password: SecretString::new("fast-pass"),
        };
        let second = core.add_account(second_req).await.expect("add second");
        assert!(!second.auto_saves_sent);
        let snap2 = core.snapshot().await.expect("snapshot2");
        assert_eq!(snap2.accounts.len(), 2);
        assert_eq!(
            snap2.settings.default_account_id,
            Some(summary.account_id),
            "existing default_account_id must not be overwritten"
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_account_connection_happy_path_missing_credentials_and_auth_or_tls_failure() {
        let root = std::env::temp_dir().join(format!("m41l-test-conn-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap = Arc::new(StubImap::ok());
        let smtp = Arc::new(StubSmtp::ok());

        let core = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot");

        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let before_snap = core.snapshot().await.expect("before snap");
        imap.clear_calls();
        smtp.clear_calls();

        // Happy path passes exact persisted ConnectionParams without mutating DB or keyring.
        core.test_account_connection(&added.account_id)
            .await
            .expect("test connection ok");
        let imap_calls = imap.calls();
        let smtp_calls = smtp.calls();
        assert_eq!(imap_calls.len(), 1);
        assert_eq!(imap_calls[0].host, "imap.mail.me.com");
        assert_eq!(imap_calls[0].port, 993);
        assert_eq!(imap_calls[0].tls_mode, TlsMode::ImplicitTls);
        assert_eq!(imap_calls[0].username, "alice");
        assert_eq!(imap_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        assert_eq!(smtp_calls.len(), 1);
        assert_eq!(smtp_calls[0].host, "smtp.mail.me.com");
        assert_eq!(smtp_calls[0].port, 587);
        assert_eq!(smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(smtp_calls[0].username, "alice@icloud.com");
        assert_eq!(smtp_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        assert_eq!(core.snapshot().await.expect("after ok snap"), before_snap);
        assert_eq!(creds.len(), 2);

        // AuthRejected and TlsError propagate cleanly without mutating DB or keyring.
        let auth_err = CoreError::AuthRejected {
            host: String::from("imap.mail.me.com"),
            port: 993,
        };
        imap.set_result(Err(auth_err.clone()));
        assert_eq!(
            core.test_account_connection(&added.account_id)
                .await
                .unwrap_err(),
            auth_err
        );

        let tls_err = CoreError::TlsError {
            host: String::from("smtp.mail.me.com"),
            port: 587,
            reason: "tls_handshake_failed",
        };
        imap.set_result(Ok(()));
        smtp.set_result(Err(tls_err.clone()));
        assert_eq!(
            core.test_account_connection(&added.account_id)
                .await
                .unwrap_err(),
            tls_err
        );
        assert_eq!(core.snapshot().await.expect("after err snap"), before_snap);
        assert_eq!(creds.len(), 2);

        // Missing smtp_pass or imap_pass aborts BEFORE any network probes.
        smtp.set_result(Ok(()));
        imap.clear_calls();
        smtp.clear_calls();
        creds
            .delete(&added.account_id, CredentialSlot::SmtpPass)
            .expect("delete smtp_pass");
        assert_eq!(
            core.test_account_connection(&added.account_id)
                .await
                .unwrap_err(),
            CoreError::MissingCredentials {
                account_id: added.account_id.clone()
            }
        );
        assert!(imap.calls().is_empty(), "missing smtp_pass must abort before IMAP probe");
        assert!(smtp.calls().is_empty(), "missing smtp_pass must abort before SMTP probe");

        creds
            .delete(&added.account_id, CredentialSlot::ImapPass)
            .expect("delete imap_pass");
        assert_eq!(
            core.test_account_connection(&added.account_id)
                .await
                .unwrap_err(),
            CoreError::MissingCredentials {
                account_id: added.account_id.clone()
            }
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());

        // Unknown account_id fails pre-network without touching IMAP/SMTP.
        assert_eq!(
            core.test_account_connection(&AccountId::new_v7())
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_blank_and_new_password_verification_validation_and_events() {
        let root = std::env::temp_dir().join(format!("m41l-upd-conn-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap = Arc::new(StubImap::ok());
        let smtp = Arc::new(StubSmtp::ok());

        let core = CoreHandle::boot_with_ports(
            paths,
            creds.clone(),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot");
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let _ = refresh_rx.recv().await.expect("add refresh");
        imap.clear_calls();
        smtp.clear_calls();

        // Unknown account_id with replacement passwords fails pre-network and writes zero keyring entries.
        let unknown_acct = AccountId::new_v7();
        let unknown_req = UpdateAccountConnectionRequest {
            account_id: unknown_acct.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("Ghost"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("ghost"),
            imap_password: Some(SecretString::new("ghost-pass")),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("ghost@icloud.com"),
            smtp_password: Some(SecretString::new("ghost-pass")),
        };
        assert_eq!(
            core.update_account_connection(unknown_req).await.unwrap_err(),
            CoreError::Validation("Account not found")
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());
        assert!(matches!(
            creds.get(&unknown_acct, CredentialSlot::ImapPass),
            Err(CoreError::MissingCredentials { .. })
        ));
        assert!(matches!(
            creds.get(&unknown_acct, CredentialSlot::SmtpPass),
            Err(CoreError::MissingCredentials { .. })
        ));

        // Validation failure (iCloud non-@icloud.com smtp_username) blocks network/keyring/DB.
        let invalid_req = UpdateAccountConnectionRequest {
            account_id: added.account_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("M41"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: None,
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@custom.example"),
            smtp_password: None,
        };
        assert_eq!(
            core.update_account_connection(invalid_req).await.unwrap_err(),
            CoreError::Validation("iCloud SMTP username must end with @icloud.com")
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());

        // Blank password reuses stored keyring secrets, preserves sender_identities, emits AccountUpdated + SnapshotChanged.
        let blank_pw_req = UpdateAccountConnectionRequest {
            account_id: added.account_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("  M41 Personal  "),
            imap_host: String::from(" imap.mail.me.com "),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from(" alice-imap "),
            imap_password: None,
            smtp_host: String::from(" smtp.mail.me.com "),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from(" alice2@icloud.com "),
            smtp_password: None,
        };
        let updated = core
            .update_account_connection(blank_pw_req)
            .await
            .expect("blank password edit");
        assert_eq!(updated.display_name, "M41 Personal");
        assert_eq!(updated.imap_username, "alice-imap");
        assert_eq!(updated.smtp_username, "alice2@icloud.com");
        assert_eq!(updated.sender_identities, added.sender_identities);
        let blank_imap_calls = imap.calls();
        let blank_smtp_calls = smtp.calls();
        assert_eq!(blank_imap_calls.len(), 1);
        assert_eq!(blank_imap_calls[0].host, "imap.mail.me.com");
        assert_eq!(blank_imap_calls[0].port, 993);
        assert_eq!(blank_imap_calls[0].tls_mode, TlsMode::ImplicitTls);
        assert_eq!(blank_imap_calls[0].username, "alice-imap");
        assert_eq!(blank_imap_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        assert_eq!(blank_smtp_calls.len(), 1);
        assert_eq!(blank_smtp_calls[0].host, "smtp.mail.me.com");
        assert_eq!(blank_smtp_calls[0].port, 587);
        assert_eq!(blank_smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(blank_smtp_calls[0].username, "alice2@icloud.com");
        assert_eq!(blank_smtp_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(added.account_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Verification failure on replacement password leaves keyring and SQLite untouched.
        imap.clear_calls();
        smtp.clear_calls();
        let smtp_fail = CoreError::AuthRejected {
            host: String::from("smtp.fastmail.com"),
            port: 465,
        };
        smtp.set_result(Err(smtp_fail.clone()));
        let fail_req = UpdateAccountConnectionRequest {
            account_id: added.account_id.clone(),
            provider_kind: ProviderKind::Fastmail,
            display_name: String::from("Fastmail"),
            imap_host: String::from("imap.fastmail.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice@fastmail.fm"),
            imap_password: Some(SecretString::new("wrong-new-pass")),
            smtp_host: String::from("smtp.fastmail.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("alice@fastmail.fm"),
            smtp_password: Some(SecretString::new("wrong-new-pass")),
        };
        assert_eq!(
            core.update_account_connection(fail_req).await.unwrap_err(),
            smtp_fail
        );
        assert_eq!(
            creds
                .get(&added.account_id, CredentialSlot::ImapPass)
                .expect("old imap")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&added.account_id, CredentialSlot::SmtpPass)
                .expect("old smtp")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            core.snapshot().await.expect("snap").accounts[0].display_name,
            "M41 Personal"
        );

        // Passing replacement password verifies trimmed endpoints + new password, updates keyring, and emits events.
        imap.clear_calls();
        smtp.clear_calls();
        smtp.set_result(Ok(()));
        let new_pw_req = UpdateAccountConnectionRequest {
            account_id: added.account_id.clone(),
            provider_kind: ProviderKind::Fastmail,
            display_name: String::from("  Fastmail  "),
            imap_host: String::from(" imap.fastmail.com "),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from(" alice@fastmail.fm "),
            imap_password: Some(SecretString::new("fresh-app-pass")),
            smtp_host: String::from(" smtp.fastmail.com "),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from(" alice@fastmail.fm "),
            smtp_password: Some(SecretString::new("fresh-app-pass")),
        };
        let replaced = core
            .update_account_connection(new_pw_req)
            .await
            .expect("new password edit");
        let new_imap_calls = imap.calls();
        let new_smtp_calls = smtp.calls();
        assert_eq!(new_imap_calls.len(), 1);
        assert_eq!(new_imap_calls[0].host, "imap.fastmail.com");
        assert_eq!(new_imap_calls[0].port, 993);
        assert_eq!(new_imap_calls[0].tls_mode, TlsMode::ImplicitTls);
        assert_eq!(new_imap_calls[0].username, "alice@fastmail.fm");
        assert_eq!(new_imap_calls[0].password.expose_secret(), "fresh-app-pass");
        assert_eq!(new_smtp_calls.len(), 1);
        assert_eq!(new_smtp_calls[0].host, "smtp.fastmail.com");
        assert_eq!(new_smtp_calls[0].port, 465);
        assert_eq!(new_smtp_calls[0].tls_mode, TlsMode::ImplicitTls);
        assert_eq!(new_smtp_calls[0].username, "alice@fastmail.fm");
        assert_eq!(new_smtp_calls[0].password.expose_secret(), "fresh-app-pass");
        assert_eq!(replaced.display_name, "Fastmail");
        assert_eq!(replaced.provider_kind, ProviderKind::Fastmail);
        assert!(!replaced.auto_saves_sent);
        assert_eq!(replaced.sender_identities, added.sender_identities);
        assert_eq!(
            creds
                .get(&added.account_id, CredentialSlot::ImapPass)
                .expect("new imap")
                .expose_secret(),
            "fresh-app-pass"
        );
        assert_eq!(
            creds
                .get(&added.account_id, CredentialSlot::SmtpPass)
                .expect("new smtp")
                .expose_secret(),
            "fresh-app-pass"
        );
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(added.account_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Blank-password edit with missing stored credential aborts pre-network.
        imap.clear_calls();
        smtp.clear_calls();
        creds
            .delete(&added.account_id, CredentialSlot::ImapPass)
            .expect("drop imap_pass");
        let missing_slot_req = UpdateAccountConnectionRequest {
            account_id: added.account_id.clone(),
            provider_kind: ProviderKind::Fastmail,
            display_name: String::from("Fastmail"),
            imap_host: String::from("imap.fastmail.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice@fastmail.fm"),
            imap_password: None,
            smtp_host: String::from("smtp.fastmail.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("alice@fastmail.fm"),
            smtp_password: None,
        };
        assert_eq!(
            core.update_account_connection(missing_slot_req)
                .await
                .unwrap_err(),
            CoreError::MissingCredentials {
                account_id: added.account_id.clone()
            }
        );
        assert!(imap.calls().is_empty());
        assert!(smtp.calls().is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_restores_previous_secrets_on_partial_keyring_sqlite_or_cancel_failure()
    {
        let root = std::env::temp_dir().join(format!("m41l-upd-rb-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();

        let make_edit_req = |display_name: &str, pw: &str| UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: display_name.to_owned(),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: Some(SecretString::new(pw)),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: Some(SecretString::new(pw)),
        };

        // 1) Partial keyring write failure (SmtpPass fails) restores previous ImapPass and skips SQLite.
        creds.fail_writes_for(Some(CredentialSlot::SmtpPass));
        assert_eq!(
            core.update_account_connection(make_edit_req("ShouldNotSave", "temp-new-pass"))
                .await
                .unwrap_err(),
            CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            }
        );
        creds.fail_writes_for(None);
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("restored imap")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("intact smtp")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(core.snapshot().await.expect("snap").accounts[0].display_name, "M41");

        // 2) SQLite UPDATE failure restores BOTH previous secrets (never deleting them).
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch(
                "CREATE TRIGGER fail_account_update BEFORE UPDATE ON accounts
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated update failure');
                 END;",
            )
            .expect("install trigger");
        }
        assert_eq!(
            core.update_account_connection(make_edit_req("TriggerFail", "pw-before-db-fail"))
                .await
                .unwrap_err(),
            CoreError::Storage {
                op: "update_account_connection",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("restored imap after db fail")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("restored smtp after db fail")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch("DROP TRIGGER fail_account_update;")
                .expect("drop trigger");
        }

        // 3) Pre-commit cancellation after keyring writes restores BOTH previous secrets.
        let store_lock = core.store.lock().await;
        let core_bg = Arc::clone(&core);
        let cancel_req = make_edit_req("CancelledEdit", "cancelled-new-pass");
        let handle = tokio::spawn(async move {
            core_bg.update_account_connection(cancel_req).await
        });

        for _ in 0..100 {
            if creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .is_ok_and(|s| s.expose_secret() == "cancelled-new-pass")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("written before cancel")
                .expose_secret(),
            "cancelled-new-pass"
        );

        handle.abort();
        let _ = handle.await;
        drop(store_lock);

        for _ in 0..100 {
            if creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .is_ok_and(|s| s.expose_secret() == "abcd-efgh-ijkl-mnop")
                && creds
                    .get(&acct_id, CredentialSlot::SmtpPass)
                    .is_ok_and(|s| s.expose_secret() == "abcd-efgh-ijkl-mnop")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("restored imap after cancel")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("restored smtp after cancel")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(core.snapshot().await.expect("snap").accounts[0].display_name, "M41");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_mid_write_cancellation_restores_previous_secrets() {
        let root =
            std::env::temp_dir().join(format!("m41l-upd-midwrite-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        struct BlockingUpdateStore {
            inner: InMemoryCredentialStore,
            block_next_imap: Arc<AtomicBool>,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            set_returned: Arc<AtomicBool>,
        }

        impl CredentialStore for BlockingUpdateStore {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                let blocking = slot == CredentialSlot::ImapPass
                    && self.block_next_imap.swap(false, Ordering::SeqCst);
                if blocking {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let res = self.inner.set(account_id, slot, secret);
                if blocking {
                    self.set_returned.store(true, Ordering::SeqCst);
                }
                res
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        let block_next_imap = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let set_returned = Arc::new(AtomicBool::new(false));
        let creds = Arc::new(BlockingUpdateStore {
            inner: InMemoryCredentialStore::new(),
            block_next_imap: Arc::clone(&block_next_imap),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            set_returned: Arc::clone(&set_returned),
        });

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths,
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );
        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();

        block_next_imap.store(true, Ordering::SeqCst);
        let core_bg = Arc::clone(&core);
        let acct_for_req = acct_id.clone();
        let handle = tokio::spawn(async move {
            core_bg
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_for_req,
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("MidWriteCancel"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: Some(SecretString::new("midwrite-new-pass")),
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: Some(SecretString::new("midwrite-new-pass")),
                })
                .await
        });

        for _ in 0..100 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst));

        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.store(true, Ordering::SeqCst);

        for _ in 0..100 {
            if set_returned.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(set_returned.load(Ordering::SeqCst));

        for _ in 0..100 {
            if creds
                .inner
                .get(&acct_id, CredentialSlot::ImapPass)
                .is_ok_and(|s| s.expose_secret() == "abcd-efgh-ijkl-mnop")
                && creds
                    .inner
                    .get(&acct_id, CredentialSlot::SmtpPass)
                    .is_ok_and(|s| s.expose_secret() == "abcd-efgh-ijkl-mnop")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            creds
                .inner
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("restored imap")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .inner
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("restored smtp")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(core.snapshot().await.expect("snap").accounts[0].display_name, "M41");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_preferences_runs_offline_with_zero_network_or_keyring_calls() {
        let root = std::env::temp_dir().join(format!("m41l-prefs-off-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        // Seed account first, then reboot CoreHandle with failing network stubs and forbidden keyring store.
        {
            let creds = Arc::new(InMemoryCredentialStore::new());
            let core_seed = CoreHandle::boot_with_ports(
                paths.clone(),
                creds,
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot seed");
            core_seed
                .add_account(valid_icloud_request())
                .await
                .expect("seed account");
            core_seed.shutdown().await.expect("shutdown seed");
        }

        struct ForbiddenCredentialStore;
        impl CredentialStore for ForbiddenCredentialStore {
            fn set(&self, _: &AccountId, _: CredentialSlot, _: &SecretString) -> Result<(), CoreError> {
                panic!("update_account_preferences must never call CredentialStore::set");
            }
            fn get(&self, _: &AccountId, _: CredentialSlot) -> Result<SecretString, CoreError> {
                panic!("update_account_preferences must never call CredentialStore::get");
            }
            fn delete(&self, _: &AccountId, _: CredentialSlot) -> Result<(), CoreError> {
                panic!("update_account_preferences must never call CredentialStore::delete");
            }
        }

        let imap = Arc::new(StubImap::err(CoreError::ConnectionFailed {
            host: String::from("offline"),
            port: 993,
            reason: "offline",
        }));
        let smtp = Arc::new(StubSmtp::err(CoreError::ConnectionFailed {
            host: String::from("offline"),
            port: 587,
            reason: "offline",
        }));
        let core = CoreHandle::boot_with_ports(
            paths,
            Arc::new(ForbiddenCredentialStore),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot offline");
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let snap = core.snapshot().await.expect("snap");
        let acct_id = snap.accounts[0].account_id.clone();
        let orig_ident = snap.accounts[0].sender_identities[0].identity_id.clone();

        // Invalid input rejected without mutating DB.
        assert_eq!(
            core.update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("Support"),
                    email_address: String::from("not-an-email"),
                },
            )
            .await
            .unwrap_err(),
            CoreError::Validation("Invalid From email address")
        );

        // Add non-default identity offline -> emits AccountUpdated + SnapshotChanged.
        let after_add = core
            .update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("Support"),
                    email_address: String::from("support@m41domain.example"),
                },
            )
            .await
            .expect("add identity offline");
        assert_eq!(after_add.imap_username, "alice");
        assert_eq!(after_add.smtp_username, "alice@icloud.com");
        assert_eq!(after_add.sender_identities.len(), 2);
        let second_id = after_add.sender_identities[1].identity_id.clone();
        assert!(!after_add.sender_identities[1].is_default);
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(acct_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Switch default offline.
        let after_default = core
            .update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::SetDefaultSenderIdentity {
                    identity_id: second_id.clone(),
                },
            )
            .await
            .expect("set default offline");
        assert_eq!(after_default.sender_identities[0].identity_id, second_id);
        assert!(after_default.sender_identities[0].is_default);
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(acct_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Delete default with atomic promotion back to orig_ident offline.
        let after_promote_del = core
            .update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id: second_id,
                    promote_default_to: Some(orig_ident.clone()),
                },
            )
            .await
            .expect("promote and delete offline");
        assert_eq!(after_promote_del.sender_identities.len(), 1);
        assert_eq!(after_promote_del.sender_identities[0].identity_id, orig_ident);
        assert!(after_promote_del.sender_identities[0].is_default);
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(acct_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Sole remaining identity cannot be deleted.
        assert_eq!(
            core.update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id: orig_ident,
                    promote_default_to: None,
                },
            )
            .await
            .unwrap_err(),
            CoreError::Validation("Cannot delete sole sender identity")
        );

        // Unknown identity rejected cleanly.
        assert_eq!(
            core.update_account_preferences(
                &acct_id,
                AccountPreferenceUpdate::SetDefaultSenderIdentity {
                    identity_id: SenderIdentityId::new_v7(),
                },
            )
            .await
            .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );

        assert!(imap.calls().is_empty(), "zero IMAP calls allowed offline");
        assert!(smtp.calls().is_empty(), "zero SMTP calls allowed offline");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_recovers_missing_credentials_and_deletes_previously_missing_slot_on_db_rollback()
    {
        let root = std::env::temp_dir().join(format!("m41l-upd-missing-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");
        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();

        let make_req = |display_name: &str, pw: &str| UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: display_name.to_owned(),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: Some(SecretString::new(pw)),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: Some(SecretString::new(pw)),
        };

        // (a) When one slot is missing and SQLite UPDATE fails, rollback deletes the previously-missing slot
        //     and restores the previously-present slot.
        creds
            .delete(&acct_id, CredentialSlot::ImapPass)
            .expect("drop imap_pass");
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch(
                "CREATE TRIGGER fail_missing_slot_update BEFORE UPDATE ON accounts
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated failure');
                 END;",
            )
            .expect("install trigger");
        }
        assert_eq!(
            core.update_account_connection(make_req("RollbackMissing", "temp-recovery-pass"))
                .await
                .unwrap_err(),
            CoreError::Storage {
                op: "update_account_connection",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        assert_eq!(
            creds.get(&acct_id, CredentialSlot::ImapPass).unwrap_err(),
            CoreError::MissingCredentials {
                account_id: acct_id.clone()
            }
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("restored smtp_pass")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch("DROP TRIGGER fail_missing_slot_update;")
                .expect("drop trigger");
        }

        // (b) When both slots are missing, replacement password succeeds and restores both slots.
        creds
            .delete(&acct_id, CredentialSlot::SmtpPass)
            .expect("drop smtp_pass");
        assert!(creds.is_empty());
        let recovered = core
            .update_account_connection(make_req("Recovered", "recovered-pass"))
            .await
            .expect("recover missing creds");
        assert_eq!(recovered.display_name, "Recovered");
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("imap recovered")
                .expose_secret(),
            "recovered-pass"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("smtp recovered")
                .expose_secret(),
            "recovered-pass"
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_mid_commit_cancellation_preserves_new_credentials_for_committed_edit()
    {
        let root = std::env::temp_dir().join(format!("m41l-upd-commit-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let _ = refresh_rx.recv().await.expect("add refresh");
        let acct_id = added.account_id.clone();

        // Hold an external SQLite write lock so update_account_connection blocks in BEGIN IMMEDIATE.
        let lock_conn = SyncConnection::open(paths.db_path()).expect("open lock conn");
        lock_conn
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold external write lock");

        let core_bg = Arc::clone(&core);
        let req = UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("MidCommitUpdated"),
            imap_host: String::from("imap2.mail.me.com"),
            imap_port: 1993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice-updated"),
            imap_password: Some(SecretString::new("midcommit-new-pass")),
            smtp_host: String::from("smtp2.mail.me.com"),
            smtp_port: 2587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice2@icloud.com"),
            smtp_password: Some(SecretString::new("midcommit-new-pass")),
        };
        let handle = tokio::spawn(async move { core_bg.update_account_connection(req).await });

        for _ in 0..100 {
            if creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .is_ok_and(|s| s.expose_secret() == "midcommit-new-pass")
                && core.store.try_lock().is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(core.store.try_lock().is_err(), "commit task should hold store lock");

        // Abort caller future while SQLite commit is in flight, then release the external SQLite lock.
        handle.abort();
        let _ = handle.await;
        lock_conn.execute_batch("ROLLBACK;").expect("release lock");
        drop(lock_conn);

        // Wait for the uncancelled commit task to finish and release core.store.
        let _guard = core.store.lock().await;
        drop(_guard);

        let snap = core.snapshot().await.expect("snap");
        assert_eq!(snap.accounts[0].display_name, "MidCommitUpdated");
        assert_eq!(snap.accounts[0].imap_host, "imap2.mail.me.com");
        assert_eq!(snap.accounts[0].smtp_host, "smtp2.mail.me.com");
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("new imap preserved")
                .expose_secret(),
            "midcommit-new-pass"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("new smtp preserved")
                .expose_secret(),
            "midcommit-new-pass"
        );
        assert_eq!(control_rx.recv().await, Some(CoreEvent::AccountUpdated(acct_id)));
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn concurrent_update_account_connection_serializes_keyring_snapshot_write_and_rollback() {
        let root = std::env::temp_dir().join(format!("m41l-upd-conc-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        // Commit first replacement password to inner store BEFORE blocking so any unserialized
        // concurrent edit or premature lock release snapshots "first-cancelled-pw".
        struct BlockingFirstEditStore {
            inner: InMemoryCredentialStore,
            block_secret: &'static str,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            saw_uncommitted: Arc<AtomicBool>,
            early_second_access: Arc<AtomicBool>,
        }

        impl CredentialStore for BlockingFirstEditStore {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                if secret.expose_secret() == "second-temp-pw"
                    && !self.release.load(Ordering::SeqCst)
                {
                    self.early_second_access.store(true, Ordering::SeqCst);
                }
                self.inner.set(account_id, slot, secret)?;
                if slot == CredentialSlot::ImapPass && secret.expose_secret() == self.block_secret {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                if self.started.load(Ordering::SeqCst) && !self.release.load(Ordering::SeqCst) {
                    self.early_second_access.store(true, Ordering::SeqCst);
                }
                let secret = self.inner.get(account_id, slot)?;
                if secret.expose_secret() == self.block_secret {
                    self.saw_uncommitted.store(true, Ordering::SeqCst);
                }
                Ok(secret)
            }

            fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let saw_uncommitted = Arc::new(AtomicBool::new(false));
        let early_second_access = Arc::new(AtomicBool::new(false));
        let creds = Arc::new(BlockingFirstEditStore {
            inner: InMemoryCredentialStore::new(),
            block_secret: "first-cancelled-pw",
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            saw_uncommitted: Arc::clone(&saw_uncommitted),
            early_second_access: Arc::clone(&early_second_access),
        });

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );
        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();

        // Install a trigger that fails ONLY for "SecondShouldRollback" so if second edit snapshots
        // first's cancelled secret instead of the restored original secret, rollback would leave stale data.
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch(
                "CREATE TRIGGER fail_second_edit BEFORE UPDATE ON accounts
                 WHEN NEW.display_name = 'SecondShouldRollback'
                 BEGIN
                     SELECT RAISE(ABORT, 'second edit fails');
                 END;",
            )
            .expect("install trigger");
        }

        let core_1 = Arc::clone(&core);
        let req_1 = UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("FirstCancelled"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: Some(SecretString::new("first-cancelled-pw")),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: Some(SecretString::new("first-cancelled-pw")),
        };
        let handle_1 = tokio::spawn(async move { core_1.update_account_connection(req_1).await });

        for _ in 0..100 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst), "first edit must hold keyring_edit_lock");

        // Launch second concurrent edit while first is blocked mid-write; it must wait until first restores.
        let core_2 = Arc::clone(&core);
        let req_2 = UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("SecondShouldRollback"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: Some(SecretString::new("second-temp-pw")),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: Some(SecretString::new("second-temp-pw")),
        };
        let handle_2 = tokio::spawn(async move { core_2.update_account_connection(req_2).await });

        // Cancel first edit while blocked; handle_2 must remain blocked both before and right after
        // abort until release lets first's drop-triggered rollback finish under keyring_edit_lock.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !handle_2.is_finished(),
            "second edit must block on keyring_edit_lock while first edit writes"
        );
        handle_1.abort();
        let _ = handle_1.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !handle_2.is_finished(),
            "second edit must remain blocked until drop-triggered rollback finishes"
        );
        assert!(
            !early_second_access.load(Ordering::SeqCst),
            "second edit must not read or write credentials before rollback completes"
        );
        release.store(true, Ordering::SeqCst);

        // Second edit must acquire lock only after first's rollback finished, snapshot original secret,
        // hit the SQLite trigger, and restore the original secret (not "first-cancelled-pw").
        let err_2 = handle_2.await.expect("join second").expect_err("second fails db");
        assert!(
            !saw_uncommitted.load(Ordering::SeqCst),
            "second edit must never snapshot uncommitted cancelled secret"
        );
        assert_eq!(
            err_2,
            CoreError::Storage {
                op: "update_account_connection",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        assert_eq!(
            creds
                .inner
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("original imap restored")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .inner
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("original smtp restored")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(core.snapshot().await.expect("snap").accounts[0].display_name, "M41");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_preferences_mid_commit_cancellation_commits_and_delivers_events() {
        let root = std::env::temp_dir().join(format!("m41l-prefs-cancel-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds,
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let _ = refresh_rx.recv().await.expect("add refresh");
        let acct_id = added.account_id.clone();

        // Hold an external SQLite write lock so apply_account_preference_update blocks in BEGIN IMMEDIATE.
        let lock_conn = SyncConnection::open(paths.db_path()).expect("open lock conn");
        lock_conn
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold external write lock");

        let core_bg = Arc::clone(&core);
        let acct_for_bg = acct_id.clone();
        let handle = tokio::spawn(async move {
            core_bg
                .update_account_preferences(
                    &acct_for_bg,
                    AccountPreferenceUpdate::AddSenderIdentity {
                        display_name: String::from("Support"),
                        email_address: String::from("support@m41domain.example"),
                    },
                )
                .await
        });

        for _ in 0..100 {
            if core.store.try_lock().is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(core.store.try_lock().is_err(), "commit task should hold store lock");

        // Abort caller future mid-commit, then release the external SQLite lock.
        handle.abort();
        let _ = handle.await;
        lock_conn.execute_batch("ROLLBACK;").expect("release lock");
        drop(lock_conn);

        // Wait for the uncancelled commit task to complete and release core.store.
        let _guard = core.store.lock().await;
        drop(_guard);

        let snap = core.snapshot().await.expect("snap");
        assert_eq!(snap.accounts[0].sender_identities.len(), 2);
        assert_eq!(
            snap.accounts[0].sender_identities[1].email_address,
            "support@m41domain.example"
        );
        assert_eq!(control_rx.recv().await, Some(CoreEvent::AccountUpdated(acct_id)));
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_account_connection_and_blank_edit_serialize_with_concurrent_password_rotation() {
        let root = std::env::temp_dir().join(format!("m41l-conc-read-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        struct BlockingWriteStore {
            inner: InMemoryCredentialStore,
            block_secret: &'static str,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }

        impl CredentialStore for BlockingWriteStore {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                self.inner.set(account_id, slot, secret)?;
                if slot == CredentialSlot::ImapPass && secret.expose_secret() == self.block_secret {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        struct BlockingImapOnHost {
            block_host: &'static str,
            started: Arc<AtomicBool>,
            release: Arc<tokio::sync::Notify>,
            calls: StdMutex<Vec<ConnectionParams>>,
        }

        impl ImapBackend for BlockingImapOnHost {
            fn verify_connection<'a>(
                &'a self,
                params: &'a ConnectionParams,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                self.calls.lock().unwrap().push(params.clone());
                let should_block = params.host == self.block_host;
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if should_block {
                        started.store(true, Ordering::SeqCst);
                        release.notified().await;
                    }
                    Ok(())
                })
            }
        }

        let write_started = Arc::new(AtomicBool::new(false));
        let write_release = Arc::new(AtomicBool::new(false));
        let creds = Arc::new(BlockingWriteStore {
            inner: InMemoryCredentialStore::new(),
            block_secret: "uncommitted-edit-pw",
            started: Arc::clone(&write_started),
            release: Arc::clone(&write_release),
        });
        let imap_started = Arc::new(AtomicBool::new(false));
        let imap_release = Arc::new(tokio::sync::Notify::new());
        let imap = Arc::new(BlockingImapOnHost {
            block_host: "imap.slow-blank.example",
            started: Arc::clone(&imap_started),
            release: Arc::clone(&imap_release),
            calls: StdMutex::new(Vec::new()),
        });
        let smtp = Arc::new(StubSmtp::ok());

        let core = Arc::new(
            CoreHandle::boot_with_ports(paths, creds.clone(), imap.clone(), smtp.clone())
                .await
                .expect("boot"),
        );
        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();

        // Part A: test_account_connection waits on keyring_edit_lock instead of reading uncommitted secret.
        let core_1 = Arc::clone(&core);
        let edit_1 = tokio::spawn(async move {
            core_1
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_id.clone(),
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("Cancelled"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: Some(SecretString::new("uncommitted-edit-pw")),
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: Some(SecretString::new("uncommitted-edit-pw")),
                })
                .await
        });
        for _ in 0..100 {
            if write_started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(write_started.load(Ordering::SeqCst));
        imap.calls.lock().unwrap().clear();
        smtp.clear_calls();

        let core_t = Arc::clone(&core);
        let acct_t = added.account_id.clone();
        let test_handle = tokio::spawn(async move { core_t.test_account_connection(&acct_t).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !test_handle.is_finished(),
            "test_account_connection must wait for keyring_edit_lock"
        );

        edit_1.abort();
        let _ = edit_1.await;
        write_release.store(true, Ordering::SeqCst);

        test_handle
            .await
            .expect("join test")
            .expect("test succeeds after rollback");
        let test_imap_calls = imap.calls.lock().unwrap().clone();
        assert_eq!(test_imap_calls.len(), 1);
        assert_eq!(test_imap_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        let test_smtp_calls = smtp.calls();
        assert_eq!(test_smtp_calls.len(), 1);
        assert_eq!(test_smtp_calls[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");

        // Part B: blank-password edit rejects commit if another edit rotates credentials mid-verification.
        let core_blank = Arc::clone(&core);
        let acct_blank = added.account_id.clone();
        let blank_handle = tokio::spawn(async move {
            core_blank
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_blank,
                    provider_kind: ProviderKind::Custom,
                    display_name: String::from("BlankAfterRotate"),
                    imap_host: String::from("imap.slow-blank.example"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: None,
                    smtp_host: String::from("smtp.slow-blank.example"),
                    smtp_port: 465,
                    smtp_tls_mode: TlsMode::ImplicitTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: None,
                })
                .await
        });
        for _ in 0..100 {
            if imap_started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(imap_started.load(Ordering::SeqCst));

        // Rotate password while blank-password edit is paused during IMAP verification.
        let rotated = core
            .update_account_connection(UpdateAccountConnectionRequest {
                account_id: added.account_id.clone(),
                provider_kind: ProviderKind::ICloud,
                display_name: String::from("Rotated"),
                imap_host: String::from("imap.mail.me.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("alice"),
                imap_password: Some(SecretString::new("rotated-pw")),
                smtp_host: String::from("smtp.mail.me.com"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("alice@icloud.com"),
                smtp_password: Some(SecretString::new("rotated-pw")),
            })
            .await
            .expect("concurrent rotation succeeds");
        assert_eq!(rotated.display_name, "Rotated");

        imap_release.notify_one();
        let blank_err = blank_handle
            .await
            .expect("join blank")
            .expect_err("blank edit must fail after concurrent rotation");
        assert_eq!(
            blank_err,
            CoreError::Runtime {
                op: "update_account_connection",
                reason: "credentials_changed_during_verification",
            }
        );
        let final_snap = core.snapshot().await.expect("final snap");
        assert_eq!(final_snap.accounts[0].display_name, "Rotated");
        assert_eq!(final_snap.accounts[0].imap_host, "imap.mail.me.com");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_shutdown_serialization_and_post_shutdown_rejection() {
        // Part A: shutdown while update_account_connection is in network verification rejects cleanly
        // with core_shut_down and never overwrites keyring.
        struct BlockingImap {
            started: Arc<AtomicBool>,
            release: Arc<tokio::sync::Notify>,
            block_next: Arc<AtomicBool>,
        }

        impl ImapBackend for BlockingImap {
            fn verify_connection<'a>(
                &'a self,
                _params: &'a ConnectionParams,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                let block = self.block_next.load(Ordering::SeqCst);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if block {
                        started.store(true, Ordering::SeqCst);
                        release.notified().await;
                    }
                    Ok(())
                })
            }
        }

        let root_a = std::env::temp_dir().join(format!("m41l-shut-pre-{}", AccountId::new_v7()));
        let paths_a = AppPaths::from_root(root_a.join("m41-mail"));
        let creds_a = Arc::new(InMemoryCredentialStore::new());
        let imap_started = Arc::new(AtomicBool::new(false));
        let imap_release = Arc::new(tokio::sync::Notify::new());
        let block_next = Arc::new(AtomicBool::new(false));
        let imap_a = Arc::new(BlockingImap {
            started: Arc::clone(&imap_started),
            release: Arc::clone(&imap_release),
            block_next: Arc::clone(&block_next),
        });
        let core_a = Arc::new(
            CoreHandle::boot_with_ports(paths_a, creds_a.clone(), imap_a, Arc::new(StubSmtp::ok()))
                .await
                .expect("boot a"),
        );
        let added_a = core_a
            .add_account(valid_icloud_request())
            .await
            .expect("seed a");

        block_next.store(true, Ordering::SeqCst);
        let core_a_bg = Arc::clone(&core_a);
        let acct_a = added_a.account_id.clone();
        let edit_a = tokio::spawn(async move {
            core_a_bg
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_a,
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("PostShutdown"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: Some(SecretString::new("should-not-write")),
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: Some(SecretString::new("should-not-write")),
                })
                .await
        });
        for _ in 0..100 {
            if imap_started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(imap_started.load(Ordering::SeqCst));

        core_a.shutdown().await.expect("shutdown a");
        imap_release.notify_one();
        assert_eq!(
            edit_a.await.expect("join a").unwrap_err(),
            CoreError::Runtime {
                op: "update_account_connection",
                reason: "core_shut_down",
            }
        );
        assert_eq!(
            creds_a
                .get(&added_a.account_id, CredentialSlot::ImapPass)
                .expect("imap intact")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds_a
                .get(&added_a.account_id, CredentialSlot::SmtpPass)
                .expect("smtp intact")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        let _ = std::fs::remove_dir_all(&root_a);

        // Part B: shutdown while update_account_connection is mid-keyring-write blocks until
        // keyring rollback completes, preventing stranded replacement secrets on process exit.
        struct BlockingMidWriteStore {
            inner: InMemoryCredentialStore,
            started: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }

        impl CredentialStore for BlockingMidWriteStore {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                self.inner.set(account_id, slot, secret)?;
                if slot == CredentialSlot::ImapPass && secret.expose_secret() == "mid-write-pw" {
                    self.started.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        let root_b = std::env::temp_dir().join(format!("m41l-shut-mid-{}", AccountId::new_v7()));
        let paths_b = AppPaths::from_root(root_b.join("m41-mail"));
        let started_b = Arc::new(AtomicBool::new(false));
        let release_b = Arc::new(AtomicBool::new(false));
        let creds_b = Arc::new(BlockingMidWriteStore {
            inner: InMemoryCredentialStore::new(),
            started: Arc::clone(&started_b),
            release: Arc::clone(&release_b),
        });
        let core_b = Arc::new(
            CoreHandle::boot_with_ports(
                paths_b,
                creds_b.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot b"),
        );
        let added_b = core_b
            .add_account(valid_icloud_request())
            .await
            .expect("seed b");

        let core_b_edit = Arc::clone(&core_b);
        let acct_b = added_b.account_id.clone();
        let edit_b = tokio::spawn(async move {
            core_b_edit
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_b,
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("MidWrite"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: Some(SecretString::new("mid-write-pw")),
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: Some(SecretString::new("mid-write-pw")),
                })
                .await
        });
        for _ in 0..100 {
            if started_b.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started_b.load(Ordering::SeqCst));

        let core_b_shut = Arc::clone(&core_b);
        let shut_handle = tokio::spawn(async move { core_b_shut.shutdown().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !shut_handle.is_finished(),
            "shutdown must wait for in-flight keyring_edit_lock write/rollback"
        );

        edit_b.abort();
        let _ = edit_b.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !shut_handle.is_finished(),
            "shutdown must remain blocked until drop-triggered rollback finishes"
        );
        release_b.store(true, Ordering::SeqCst);

        shut_handle
            .await
            .expect("join shutdown")
            .expect("shutdown succeeds after rollback");
        assert_eq!(
            creds_b
                .inner
                .get(&added_b.account_id, CredentialSlot::ImapPass)
                .expect("imap restored before shutdown return")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds_b
                .inner
                .get(&added_b.account_id, CredentialSlot::SmtpPass)
                .expect("smtp restored before shutdown return")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        let _ = std::fs::remove_dir_all(&root_b);
    }

    #[tokio::test]
    async fn update_account_connection_single_slot_password_update_and_untouched_slot_rollback() {
        let root = std::env::temp_dir().join(format!("m41l-single-slot-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap = Arc::new(StubImap::ok());
        let smtp = Arc::new(StubSmtp::ok());

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            imap.clone(),
            smtp.clone(),
        )
        .await
        .expect("boot");
        let added = core
            .add_account(valid_icloud_request())
            .await
            .expect("seed account");
        let acct_id = added.account_id.clone();
        imap.clear_calls();
        smtp.clear_calls();

        // Update only ImapPass ((Some, None)); SmtpPass is read for verification and left untouched.
        core.update_account_connection(UpdateAccountConnectionRequest {
            account_id: acct_id.clone(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("ImapOnly"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: Some(SecretString::new("only-imap-new")),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: None,
        })
        .await
        .expect("single-slot imap update");
        assert_eq!(imap.calls()[0].password.expose_secret(), "only-imap-new");
        assert_eq!(smtp.calls()[0].password.expose_secret(), "abcd-efgh-ijkl-mnop");
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("imap updated")
                .expose_secret(),
            "only-imap-new"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("smtp untouched")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );

        // Fail SQLite UPDATE on a (None, Some) edit; SmtpPass rolls back and untouched ImapPass survives.
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch(
                "CREATE TRIGGER fail_single_slot_update BEFORE UPDATE ON accounts
                 BEGIN
                     SELECT RAISE(ABORT, 'fail single slot');
                 END;",
            )
            .expect("install trigger");
        }
        let err = core
            .update_account_connection(UpdateAccountConnectionRequest {
                account_id: acct_id.clone(),
                provider_kind: ProviderKind::ICloud,
                display_name: String::from("SmtpOnlyFail"),
                imap_host: String::from("imap.mail.me.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("alice"),
                imap_password: None,
                smtp_host: String::from("smtp.mail.me.com"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("alice@icloud.com"),
                smtp_password: Some(SecretString::new("only-smtp-temp")),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::Storage {
                op: "update_account_connection",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::ImapPass)
                .expect("untouched imap preserved")
                .expose_secret(),
            "only-imap-new"
        );
        assert_eq!(
            creds
                .get(&acct_id, CredentialSlot::SmtpPass)
                .expect("smtp rolled back")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_executes_strict_five_step_barrier_in_order() {
        use super::AccountRemovalHook;

        let root = std::env::temp_dir().join(format!("m41l-rm-order-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let steps: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));

        struct OrderingHook {
            steps: Arc<StdMutex<Vec<String>>>,
            db_path: std::path::PathBuf,
            creds: Arc<InMemoryCredentialStore>,
            paths: AppPaths,
        }

        impl AccountRemovalHook for OrderingHook {
            fn stop_and_drop_account<'a>(
                &'a self,
                account_id: &'a AccountId,
            ) -> BoxFuture<'a, ()> {
                let steps = Arc::clone(&self.steps);
                let db_path = self.db_path.clone();
                let creds = Arc::clone(&self.creds);
                let paths = self.paths.clone();
                let acct = account_id.clone();
                Box::pin(async move {
                    // Step 1 must run BEFORE Step 2 (SQLite), Step 3 (CredMan), and Step 4 (blobs).
                    let conn = SyncConnection::open(&db_path).expect("open db in hook");
                    let count: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM accounts WHERE account_id = ?1",
                            rusqlite::params![acct.as_str()],
                            |r| r.get(0),
                        )
                        .expect("count account in hook");
                    assert_eq!(count, 1, "account must still exist in SQLite during Step 1");
                    assert!(
                        creds.get(&acct, CredentialSlot::ImapPass).is_ok(),
                        "credentials must still exist during Step 1"
                    );
                    assert!(
                        paths.blobs_dir().join(acct.as_str()).exists(),
                        "blob dir must still exist during Step 1"
                    );
                    steps.lock().expect("lock").push(String::from("1:hook"));
                })
            }
        }

        struct OrderingCreds {
            inner: Arc<InMemoryCredentialStore>,
            steps: Arc<StdMutex<Vec<String>>>,
            db_path: std::path::PathBuf,
            paths: AppPaths,
        }

        impl CredentialStore for OrderingCreds {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                self.inner.set(account_id, slot, secret)
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<(), CoreError> {
                // Step 3 must run AFTER Step 2 (SQLite row + cascaded sender_identities already deleted)
                // and BEFORE Step 4 (blob directories still present).
                let conn = SyncConnection::open(&self.db_path).expect("open db in cred delete");
                let acct_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM accounts WHERE account_id = ?1",
                        rusqlite::params![account_id.as_str()],
                        |r| r.get(0),
                    )
                    .expect("count accounts");
                let ident_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                        rusqlite::params![account_id.as_str()],
                        |r| r.get(0),
                    )
                    .expect("count identities");
                assert_eq!(acct_count, 0, "SQLite account must be deleted before Step 3");
                assert_eq!(ident_count, 0, "sender_identities must cascade before Step 3");
                assert!(
                    self.paths.blobs_dir().join(account_id.as_str()).exists(),
                    "blob dirs must still exist during Step 3 before Step 4"
                );
                self.steps
                    .lock()
                    .expect("lock")
                    .push(format!("3:cred:{}", slot.as_slot_str()));
                self.inner.delete(account_id, slot)
            }
        }

        let inner_creds = Arc::new(InMemoryCredentialStore::new());
        let creds = Arc::new(OrderingCreds {
            inner: Arc::clone(&inner_creds),
            steps: Arc::clone(&steps),
            db_path: paths.db_path(),
            paths: paths.clone(),
        });
        let hook = Arc::new(OrderingHook {
            steps: Arc::clone(&steps),
            db_path: paths.db_path(),
            creds: Arc::clone(&inner_creds),
            paths: paths.clone(),
        });

        let core = CoreHandle::boot_with_ports_and_hook(
            paths.clone(),
            creds,
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
            hook,
        )
        .await
        .expect("boot");

        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let acct_a = core
            .add_account(valid_icloud_request())
            .await
            .expect("add A");
        let _ = refresh_rx.recv().await.expect("add A refresh");

        let mut req_b = valid_icloud_request();
        req_b.display_name = String::from("Second");
        req_b.from_email = String::from("second@m41domain.example");
        let acct_b = core.add_account(req_b).await.expect("add B");
        let _ = refresh_rx.recv().await.expect("add B refresh");

        // Populate all 3 per-account blob dirs for both accounts.
        for dir in paths.account_blob_dirs(&acct_a.account_id) {
            std::fs::create_dir_all(&dir).expect("create A blob dir");
            std::fs::write(dir.join("msg.eml"), b"a-blob").expect("write A blob");
        }
        for dir in paths.account_blob_dirs(&acct_b.account_id) {
            std::fs::create_dir_all(&dir).expect("create B blob dir");
            std::fs::write(dir.join("keep.eml"), b"b-blob").expect("write B blob");
        }

        // Inspection returns 0 counts cleanly before removal without mutating state.
        let insp = core
            .inspect_account_removal(&acct_a.account_id)
            .await
            .expect("inspect A");
        assert_eq!(insp.unsent_drafts_count, 0);
        assert_eq!(insp.pending_outbox_count, 0);

        core.confirm_remove_account(&acct_a.account_id)
            .await
            .expect("remove A");

        // Verify strict ordering of Steps 1 -> 2 -> 3 -> 4 -> 5.
        assert_eq!(
            *steps.lock().expect("lock"),
            vec!["1:hook", "3:cred:imap_pass", "3:cred:smtp_pass"]
        );
        for dir in paths.account_blob_dirs(&acct_a.account_id) {
            assert!(!dir.exists(), "A blob dir {} must be purged in Step 4", dir.display());
        }
        for dir in paths.account_blob_dirs(&acct_b.account_id) {
            assert!(dir.join("keep.eml").exists(), "B blob dir must stay intact");
        }
        assert!(inner_creds.get(&acct_a.account_id, CredentialSlot::ImapPass).is_err());
        assert!(inner_creds.get(&acct_a.account_id, CredentialSlot::SmtpPass).is_err());
        assert!(inner_creds.get(&acct_b.account_id, CredentialSlot::ImapPass).is_ok());

        // Step 5 events delivered cleanly.
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct_a.account_id.clone()))
        );
        assert_eq!(
            refresh_rx.recv().await.expect("refresh"),
            RefreshSignal::SnapshotChanged
        );

        // Default account reassigned to B; B remains intact.
        let snap = core.snapshot().await.expect("snap");
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.accounts[0].account_id, acct_b.account_id);
        assert_eq!(snap.settings.default_account_id, Some(acct_b.account_id));

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_is_idempotent_with_missing_creds_missing_blobs_and_partial_cred_error()
    {
        let root = std::env::temp_dir().join(format!("m41l-rm-idemp-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));

        struct PartialFailCreds {
            inner: InMemoryCredentialStore,
            fail_imap_delete: AtomicBool,
            smtp_deleted: AtomicBool,
        }

        impl CredentialStore for PartialFailCreds {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                self.inner.set(account_id, slot, secret)
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<(), CoreError> {
                if slot == CredentialSlot::ImapPass && self.fail_imap_delete.load(Ordering::SeqCst)
                {
                    return Err(CoreError::Credentials {
                        op: "cred_delete",
                        reason: "platform_failure",
                    });
                }
                if slot == CredentialSlot::SmtpPass {
                    self.smtp_deleted.store(true, Ordering::SeqCst);
                }
                self.inner.delete(account_id, slot)
            }
        }

        let creds = Arc::new(PartialFailCreds {
            inner: InMemoryCredentialStore::new(),
            fail_imap_delete: AtomicBool::new(false),
            smtp_deleted: AtomicBool::new(false),
        });

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

        // (a) Account with already-missing CredMan slots (NoEntry) and missing blob directories.
        let acct1 = core.add_account(valid_icloud_request()).await.expect("add 1");
        creds
            .inner
            .delete(&acct1.account_id, CredentialSlot::ImapPass)
            .expect("pre-clear imap");
        creds
            .inner
            .delete(&acct1.account_id, CredentialSlot::SmtpPass)
            .expect("pre-clear smtp");
        core.confirm_remove_account(&acct1.account_id)
            .await
            .expect("idempotent removal succeeds");
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct1.account_id.clone()))
        );
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        // (b) Even if imap_pass deletion errors, smtp_pass deletion still executes and AccountRemoved fires.
        let acct2 = core.add_account(valid_icloud_request()).await.expect("add 2");
        creds.fail_imap_delete.store(true, Ordering::SeqCst);
        creds.smtp_deleted.store(false, Ordering::SeqCst);
        core.confirm_remove_account(&acct2.account_id)
            .await
            .expect("removal completes despite imap delete warning");
        assert!(creds.smtp_deleted.load(Ordering::SeqCst), "smtp_pass delete must still be attempted");
        assert!(creds.inner.get(&acct2.account_id, CredentialSlot::SmtpPass).is_err());
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct2.account_id))
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_sqlite_failure_unfences_and_skips_steps_3_to_5() {
        let root = std::env::temp_dir().join(format!("m41l-rm-dbfail-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));
        let mut refresh_rx = core.subscribe_refresh();

        let acct = core.add_account(valid_icloud_request()).await.expect("add");
        let _ = refresh_rx.recv().await.expect("add refresh");

        for dir in paths.account_blob_dirs(&acct.account_id) {
            std::fs::create_dir_all(&dir).expect("create blob dir");
            std::fs::write(dir.join("keep.eml"), b"untouched").expect("write blob");
        }

        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db");
            conn.execute_batch(
                "CREATE TRIGGER fail_account_delete BEFORE DELETE ON accounts
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated delete failure');
                 END;",
            )
            .expect("install trigger");
        }

        let err = core
            .confirm_remove_account(&acct.account_id)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::Storage {
                op: "delete_account",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );

        // Steps 3-5 must NOT run: CredMan secrets and blob dirs untouched, no AccountRemoved event.
        assert_eq!(
            creds
                .get(&acct.account_id, CredentialSlot::ImapPass)
                .expect("imap untouched")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        assert_eq!(
            creds
                .get(&acct.account_id, CredentialSlot::SmtpPass)
                .expect("smtp untouched")
                .expose_secret(),
            "abcd-efgh-ijkl-mnop"
        );
        for dir in paths.account_blob_dirs(&acct.account_id) {
            assert!(dir.join("keep.eml").exists(), "blob must remain untouched");
        }
        assert!(control_rx.try_recv().is_err(), "AccountRemoved must not be emitted");
        assert!(refresh_rx.try_recv().is_err(), "SnapshotChanged must not be emitted");

        // Account must be unfenced after Step 2 failure so normal commands still work.
        let insp = core
            .inspect_account_removal(&acct.account_id)
            .await
            .expect("unfenced account can be inspected again");
        assert_eq!(insp.account_id, acct.account_id);

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_fences_all_account_commands_during_step_1() {
        use tokio::sync::Notify;

        use super::AccountRemovalHook;

        struct PausingHook {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl AccountRemovalHook for PausingHook {
            fn stop_and_drop_account<'a>(
                &'a self,
                _account_id: &'a AccountId,
            ) -> BoxFuture<'a, ()> {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                })
            }
        }

        let root = std::env::temp_dir().join(format!("m41l-rm-fence-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports_and_hook(
                paths,
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
                Arc::new(PausingHook {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                }),
            )
            .await
            .expect("boot"),
        );

        let acct_a = core.add_account(valid_icloud_request()).await.expect("add A");
        let mut req_b = valid_icloud_request();
        req_b.display_name = String::from("Sibling");
        req_b.from_email = String::from("sibling@m41domain.example");
        let acct_b = core.add_account(req_b).await.expect("add B");

        let core_bg = Arc::clone(&core);
        let acct_a_id = acct_a.account_id.clone();
        let remove_task = tokio::spawn(async move { core_bg.confirm_remove_account(&acct_a_id).await });

        entered.notified().await;

        // Every account command targeting the fenced account must fail cleanly without mutating DB/keyring.
        assert_eq!(
            core.test_account_connection(&acct_a.account_id)
                .await
                .unwrap_err(),
            CoreError::Validation("Account removal in progress")
        );
        assert_eq!(
            core.update_account_connection(UpdateAccountConnectionRequest {
                account_id: acct_a.account_id.clone(),
                provider_kind: ProviderKind::ICloud,
                display_name: String::from("BlockedEdit"),
                imap_host: String::from("imap.mail.me.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("alice"),
                imap_password: Some(SecretString::new("blocked-pw")),
                smtp_host: String::from("smtp.mail.me.com"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("alice@icloud.com"),
                smtp_password: Some(SecretString::new("blocked-pw")),
            })
            .await
            .unwrap_err(),
            CoreError::Validation("Account removal in progress")
        );
        assert_eq!(
            core.update_account_preferences(
                &acct_a.account_id,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("Blocked"),
                    email_address: String::from("blocked@m41domain.example"),
                },
            )
            .await
            .unwrap_err(),
            CoreError::Validation("Account removal in progress")
        );
        assert_eq!(
            core.inspect_account_removal(&acct_a.account_id)
                .await
                .unwrap_err(),
            CoreError::Validation("Account removal in progress")
        );
        assert_eq!(
            core.confirm_remove_account(&acct_a.account_id)
                .await
                .unwrap_err(),
            CoreError::Validation("Account removal in progress")
        );

        // Unfenced sibling account remains inspectable while A is fenced.
        let sibling_insp = core
            .inspect_account_removal(&acct_b.account_id)
            .await
            .expect("sibling inspect allowed");
        assert_eq!(sibling_insp.account_id, acct_b.account_id);

        // Release Step 1 and verify removal completes cleanly.
        release.notify_one();
        remove_task
            .await
            .expect("join removal")
            .expect("removal succeeds");

        // Subsequent removal for already-deleted account fails cleanly with Account not found.
        assert_eq!(
            core.confirm_remove_account(&acct_a.account_id)
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_completes_on_caller_cancel_and_serializes_with_shutdown() {
        use tokio::sync::Notify;

        use super::AccountRemovalHook;

        struct GateHook {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl AccountRemovalHook for GateHook {
            fn stop_and_drop_account<'a>(
                &'a self,
                _account_id: &'a AccountId,
            ) -> BoxFuture<'a, ()> {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                })
            }
        }

        let root = std::env::temp_dir().join(format!("m41l-rm-cancel-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports_and_hook(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
                Arc::new(GateHook {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                }),
            )
            .await
            .expect("boot"),
        );
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

        let acct = core.add_account(valid_icloud_request()).await.expect("add");
        for dir in paths.account_blob_dirs(&acct.account_id) {
            std::fs::create_dir_all(&dir).expect("create blob dir");
            std::fs::write(dir.join("msg.eml"), b"data").expect("write blob");
        }

        // Spawn confirm_remove_account and drop/abort the caller future once Step 1 begins.
        let core_for_rm = Arc::clone(&core);
        let acct_id = acct.account_id.clone();
        let caller_handle =
            tokio::spawn(async move { core_for_rm.confirm_remove_account(&acct_id).await });
        entered.notified().await;
        caller_handle.abort();
        let _ = caller_handle.await;

        // Start shutdown concurrently; it must wait on keyring_edit_lock until removal completes.
        let shutdown_done = Arc::new(AtomicBool::new(false));
        let core_for_sd = Arc::clone(&core);
        let sd_flag = Arc::clone(&shutdown_done);
        let shutdown_handle = tokio::spawn(async move {
            let res = core_for_sd.shutdown().await;
            sd_flag.store(true, Ordering::SeqCst);
            res
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !shutdown_done.load(Ordering::SeqCst),
            "shutdown must wait until active removal releases keyring_edit_lock"
        );

        // Release Step 1 -> uncancelled removal task completes Steps 1-5, then shutdown finishes.
        release.notify_one();
        shutdown_handle
            .await
            .expect("join shutdown")
            .expect("shutdown succeeds cleanly");

        // All 5 steps completed despite caller cancellation and concurrent shutdown.
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct.account_id.clone()))
        );
        assert!(creds.is_empty(), "credentials must be deleted with zero orphans");
        for dir in paths.account_blob_dirs(&acct.account_id) {
            assert!(!dir.exists(), "blob dirs must be purged");
        }

        // Post-shutdown pre-lock guard rejects removal with explicit core_shut_down metadata.
        assert_eq!(
            core.confirm_remove_account(&acct.account_id)
                .await
                .unwrap_err(),
            CoreError::Runtime {
                op: "confirm_remove_account",
                reason: "core_shut_down",
            }
        );

        // Verify SQLite persisted deletion cleanly across restart, and check post-lock shutdown guard.
        let reopened = Arc::new(
            CoreHandle::boot_with_ports(
                paths,
                creds,
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("reopen"),
        );
        assert!(reopened.snapshot().await.expect("snap").accounts.is_empty());

        let hold = reopened.keyring_edit_lock.lock().await;
        let reopened_sd = Arc::clone(&reopened);
        let sd_task = tokio::spawn(async move { reopened_sd.shutdown().await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let reopened_rm = Arc::clone(&reopened);
        let probe_id = AccountId::new_v7();
        let queued_rm =
            tokio::spawn(async move { reopened_rm.confirm_remove_account(&probe_id).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(hold);

        sd_task.await.expect("join final sd").expect("final shutdown");
        assert_eq!(
            queued_rm.await.expect("join queued rm").unwrap_err(),
            CoreError::Runtime {
                op: "confirm_remove_account",
                reason: "core_shut_down",
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confirm_remove_account_logs_junction_rejection_without_losing_account_removed() {
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("m41l-rm-junc-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot");
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

        let acct = core.add_account(valid_icloud_request()).await.expect("add");

        // Create external target with sentinel file and point blobs/<account_id> at it via NTFS junction.
        let external = root.join("external-sentinel");
        std::fs::create_dir_all(&external).expect("create external");
        let sentinel = external.join("must-survive.txt");
        std::fs::write(&sentinel, b"safe").expect("write sentinel");

        let junc_blobs = paths.blobs_dir().join(acct.account_id.as_str());
        let output = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junc_blobs)
            .arg(&external)
            .output()
            .expect("mklink /J");
        assert!(output.status.success(), "mklink /J failed");

        let draft_dir = paths.draft_blobs_dir().join(acct.account_id.as_str());
        let outbox_dir = paths.outbox_blobs_dir().join(acct.account_id.as_str());
        std::fs::create_dir_all(&draft_dir).expect("create draft dir");
        std::fs::create_dir_all(&outbox_dir).expect("create outbox dir");
        std::fs::write(draft_dir.join("d.eml"), b"draft").expect("write draft");
        std::fs::write(outbox_dir.join("o.eml"), b"outbox").expect("write outbox");

        core.confirm_remove_account(&acct.account_id)
            .await
            .expect("removal completes and logs PathRejected without losing AccountRemoved");

        assert!(sentinel.exists(), "sentinel behind junction must never be deleted");
        assert!(!draft_dir.exists(), "real sibling draft_blobs must be purged");
        assert!(!outbox_dir.exists(), "real sibling outbox_blobs must be purged");
        assert!(creds.is_empty());
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct.account_id))
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir(&junc_blobs);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_preferences_serialized_with_confirm_remove_account_never_emits_updated_after_removed()
    {
        let root = std::env::temp_dir().join(format!("m41l-rm-pref-order-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );
        let mut control_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

        // (a) Preference write enters first (holds keyring_edit_lock -> store while SQLite writer waits
        //     on external lock); concurrent confirm_remove_account waits on keyring_edit_lock so
        //     AccountUpdated is ALWAYS emitted strictly before AccountRemoved.
        let acct1 = core.add_account(valid_icloud_request()).await.expect("add 1");
        let lock_conn = SyncConnection::open(paths.db_path()).expect("open lock conn");
        lock_conn
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold external write lock");

        let core_pref = Arc::clone(&core);
        let acct1_pref = acct1.account_id.clone();
        let pref_task = tokio::spawn(async move {
            core_pref
                .update_account_preferences(
                    &acct1_pref,
                    AccountPreferenceUpdate::AddSenderIdentity {
                        display_name: String::from("Support"),
                        email_address: String::from("support@m41domain.example"),
                    },
                )
                .await
        });

        for _ in 0..100 {
            if core.store.try_lock().is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(core.store.try_lock().is_err(), "preference write must hold store");

        let core_rm = Arc::clone(&core);
        let acct1_rm = acct1.account_id.clone();
        let rm_task = tokio::spawn(async move { core_rm.confirm_remove_account(&acct1_rm).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        lock_conn.execute_batch("COMMIT;").expect("release external lock");
        drop(lock_conn);

        pref_task
            .await
            .expect("join pref")
            .expect("pref succeeds before removal");
        rm_task
            .await
            .expect("join rm")
            .expect("removal succeeds after pref");

        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountUpdated(acct1.account_id.clone()))
        );
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct1.account_id))
        );
        assert!(control_rx.try_recv().is_err());

        // (b) confirm_remove_account queues first on keyring_edit_lock ahead of update_account_preferences:
        //     removal commits first, preference update returns Account not found, and zero AccountUpdated fires.
        let acct2 = core.add_account(valid_icloud_request()).await.expect("add 2");
        let hold = core.keyring_edit_lock.lock().await;

        let core_rm2 = Arc::clone(&core);
        let acct2_rm = acct2.account_id.clone();
        let rm2_task = tokio::spawn(async move { core_rm2.confirm_remove_account(&acct2_rm).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let core_pref2 = Arc::clone(&core);
        let acct2_pref = acct2.account_id.clone();
        let pref2_task = tokio::spawn(async move {
            core_pref2
                .update_account_preferences(
                    &acct2_pref,
                    AccountPreferenceUpdate::AddSenderIdentity {
                        display_name: String::from("Late"),
                        email_address: String::from("late@m41domain.example"),
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(hold);

        rm2_task.await.expect("join rm2").expect("rm2 succeeds");
        assert_eq!(
            pref2_task.await.expect("join pref2").unwrap_err(),
            CoreError::Validation("Account not found")
        );
        assert_eq!(
            control_rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct2.account_id))
        );
        assert!(control_rx.try_recv().is_err(), "AccountUpdated must never follow AccountRemoved");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_concurrent_removal_before_first_keyring_read_returns_account_not_found()
    {
        let root = std::env::temp_dir().join(format!("m41l-rm-pre-recheck-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths,
                creds,
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        let acct = core.add_account(valid_icloud_request()).await.expect("add");
        let hold = core.keyring_edit_lock.lock().await;

        // Queue confirm_remove_account first on FIFO keyring_edit_lock.
        let core_rm = Arc::clone(&core);
        let acct_rm = acct.account_id.clone();
        let rm_task = tokio::spawn(async move { core_rm.confirm_remove_account(&acct_rm).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Spawn blank-password update_account_connection: passes initial lookup (account still in DB)
        // and queues behind confirm_remove_account on the first keyring_edit_lock.
        let core_upd = Arc::clone(&core);
        let acct_upd = acct.account_id.clone();
        let upd_task = tokio::spawn(async move {
            core_upd
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_upd,
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("ConcurrentBlank"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: None,
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: None,
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        drop(hold);

        rm_task.await.expect("join rm").expect("removal succeeds");
        assert_eq!(
            upd_task.await.expect("join upd").unwrap_err(),
            CoreError::Validation("Account not found")
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_concurrent_removal_during_verification_aborts_without_keyring_writes()
    {
        use std::sync::atomic::AtomicUsize;

        use tokio::sync::Notify;

        struct PausingImap {
            pause_next: AtomicBool,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl ImapBackend for PausingImap {
            fn verify_connection<'a>(
                &'a self,
                _params: &'a ConnectionParams,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                let should_pause = self.pause_next.swap(false, Ordering::SeqCst);
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if should_pause {
                        entered.notify_one();
                        release.notified().await;
                    }
                    Ok(())
                })
            }
        }

        struct CountingCreds {
            inner: InMemoryCredentialStore,
            set_calls: AtomicUsize,
        }

        impl CredentialStore for CountingCreds {
            fn set(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
                secret: &SecretString,
            ) -> Result<(), CoreError> {
                self.set_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.set(account_id, slot, secret)
            }

            fn get(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<SecretString, CoreError> {
                self.inner.get(account_id, slot)
            }

            fn delete(
                &self,
                account_id: &AccountId,
                slot: CredentialSlot,
            ) -> Result<(), CoreError> {
                self.inner.delete(account_id, slot)
            }
        }

        let root = std::env::temp_dir().join(format!("m41l-rm-post-verify-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(CountingCreds {
            inner: InMemoryCredentialStore::new(),
            set_calls: AtomicUsize::new(0),
        });
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let imap = Arc::new(PausingImap {
            pause_next: AtomicBool::new(false),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths,
                creds.clone(),
                imap.clone(),
                Arc::new(StubSmtp::ok()),
            )
            .await
            .expect("boot"),
        );

        // Run for both (a) blank-password and (b) replacement-password update requests.
        for replacement_passwords in [false, true] {
            let acct = core.add_account(valid_icloud_request()).await.expect("add");
            creds.set_calls.store(0, Ordering::SeqCst);
            imap.pause_next.store(true, Ordering::SeqCst);

            let core_upd = Arc::clone(&core);
            let acct_id = acct.account_id.clone();
            let upd_task = tokio::spawn(async move {
                core_upd
                    .update_account_connection(UpdateAccountConnectionRequest {
                        account_id: acct_id,
                        provider_kind: ProviderKind::ICloud,
                        display_name: String::from("RacedEdit"),
                        imap_host: String::from("imap.mail.me.com"),
                        imap_port: 993,
                        imap_tls_mode: TlsMode::ImplicitTls,
                        imap_username: String::from("alice"),
                        imap_password: replacement_passwords
                            .then(|| SecretString::new("raced-new-pass")),
                        smtp_host: String::from("smtp.mail.me.com"),
                        smtp_port: 587,
                        smtp_tls_mode: TlsMode::RequiredStartTls,
                        smtp_username: String::from("alice@icloud.com"),
                        smtp_password: replacement_passwords
                            .then(|| SecretString::new("raced-new-pass")),
                    })
                    .await
            });

            entered.notified().await;
            core.confirm_remove_account(&acct.account_id)
                .await
                .expect("remove while verify paused");
            release.notify_one();

            assert_eq!(
                upd_task.await.expect("join upd").unwrap_err(),
                CoreError::Validation("Account not found")
            );
            assert_eq!(
                creds.set_calls.load(Ordering::SeqCst),
                0,
                "post-removal recheck must prevent CredentialStore::set writes (replacement={replacement_passwords})"
            );
            assert!(creds.inner.is_empty());
        }

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_serialized_with_confirm_remove_account_never_emits_updated_after_removed()
    {
        use tokio::sync::{Mutex, mpsc};

        use super::AccountRemovalHook;

        struct AssertUpdatedQueuedHook {
            expected_account: AccountId,
            control_rx: Arc<Mutex<mpsc::UnboundedReceiver<CoreEvent>>>,
            saw_updated_before_step_1: Arc<AtomicBool>,
        }

        impl AccountRemovalHook for AssertUpdatedQueuedHook {
            fn stop_and_drop_account<'a>(
                &'a self,
                _account_id: &'a AccountId,
            ) -> BoxFuture<'a, ()> {
                let expected = self.expected_account.clone();
                let control_rx = Arc::clone(&self.control_rx);
                let flag = Arc::clone(&self.saw_updated_before_step_1);
                Box::pin(async move {
                    let mut rx = control_rx.lock().await;
                    if let Ok(CoreEvent::AccountUpdated(id)) = rx.try_recv()
                        && id == expected
                    {
                        flag.store(true, Ordering::SeqCst);
                    }
                })
            }
        }

        let root = std::env::temp_dir().join(format!("m41l-rm-conn-order-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());

        // Seed an account first, then reopen with the ordering hook pinned to its account_id.
        let seed_core = CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("seed boot");
        let acct = seed_core
            .add_account(valid_icloud_request())
            .await
            .expect("seed add");
        seed_core.shutdown().await.expect("seed shutdown");

        let (placeholder_tx, placeholder_rx) = mpsc::unbounded_channel();
        drop(placeholder_tx);
        let shared_rx = Arc::new(Mutex::new(placeholder_rx));
        let saw_updated_before_step_1 = Arc::new(AtomicBool::new(false));
        let core = Arc::new(
            CoreHandle::boot_with_ports_and_hook(
                paths.clone(),
                creds.clone(),
                Arc::new(StubImap::ok()),
                Arc::new(StubSmtp::ok()),
                Arc::new(AssertUpdatedQueuedHook {
                    expected_account: acct.account_id.clone(),
                    control_rx: Arc::clone(&shared_rx),
                    saw_updated_before_step_1: Arc::clone(&saw_updated_before_step_1),
                }),
            )
            .await
            .expect("boot"),
        );
        let mut real_rx = core.take_control_receiver().await.expect("control rx");
        assert_eq!(real_rx.recv().await, Some(CoreEvent::SnapshotReady));
        *shared_rx.lock().await = real_rx;

        // Hold an external SQLite write lock so update_account_connection pauses while holding
        // keyring_edit_lock -> store, letting confirm_remove_account queue on keyring_edit_lock.
        let lock_conn = SyncConnection::open(paths.db_path()).expect("open lock conn");
        lock_conn
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold external write lock");

        let core_upd = Arc::clone(&core);
        let acct_upd = acct.account_id.clone();
        let upd_task = tokio::spawn(async move {
            core_upd
                .update_account_connection(UpdateAccountConnectionRequest {
                    account_id: acct_upd,
                    provider_kind: ProviderKind::ICloud,
                    display_name: String::from("Renamed"),
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("alice"),
                    imap_password: None,
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("alice@icloud.com"),
                    smtp_password: None,
                })
                .await
        });

        for _ in 0..100 {
            if core.store.try_lock().is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(core.store.try_lock().is_err(), "connection update must hold store");

        let core_rm = Arc::clone(&core);
        let acct_rm = acct.account_id.clone();
        let rm_task = tokio::spawn(async move { core_rm.confirm_remove_account(&acct_rm).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        lock_conn.execute_batch("COMMIT;").expect("release external lock");
        drop(lock_conn);

        upd_task
            .await
            .expect("join upd")
            .expect("update commits before removal");
        rm_task
            .await
            .expect("join rm")
            .expect("removal completes after update");

        assert!(
            saw_updated_before_step_1.load(Ordering::SeqCst),
            "AccountUpdated must be enqueued before confirm_remove_account enters Step 1"
        );
        let mut rx = shared_rx.lock().await;
        assert_eq!(
            rx.recv().await,
            Some(CoreEvent::AccountRemoved(acct.account_id))
        );
        assert!(rx.try_recv().is_err(), "no event may trail AccountRemoved");

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
