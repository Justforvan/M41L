//! Asynchronous `CoreHandle` coordinating UI requests, lossless control events, and coalesced refreshes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, broadcast, mpsc};

use crate::credentials::{CredentialSlot, CredentialStore, WindowsCredentialStore};
use crate::domain::{
    AccountId, AccountSummary, AddAccountRequest, AppSnapshot, SenderIdentityId, SyncInterval,
    validate_account_request,
};
use crate::error::CoreError;
use crate::net::{ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend};
use crate::presets::preset_for;
use crate::storage_paths::AppPaths;
use crate::store::{NewAccountRecord, ReadPool, SqliteStore};

/// Lossless control events delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    SnapshotReady,
}

/// Coalesced refresh signals delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSignal {
    SnapshotChanged,
}

/// Serializes keyring writes against drop-triggered rollback deletes on cancellation.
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

/// Best-effort rollback guard deleting keyring slots if `add_account` is cancelled before commit dispatch.
struct KeyringRollbackGuard {
    credentials: Arc<dyn CredentialStore>,
    account_id: AccountId,
    write_sync: Arc<KeyringWriteSync>,
    armed: bool,
}

impl KeyringRollbackGuard {
    fn new(
        credentials: Arc<dyn CredentialStore>,
        account_id: AccountId,
        write_sync: Arc<KeyringWriteSync>,
    ) -> Self {
        Self {
            credentials,
            account_id,
            write_sync,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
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
        let cleanup = move || {
            let _op = write_sync.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = creds.delete(&account_id, CredentialSlot::ImapPass);
            let _ = creds.delete(&account_id, CredentialSlot::SmtpPass);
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
            credentials,
            imap,
            smtp,
            control_tx,
            control_rx: Mutex::new(Some(control_rx)),
            refresh_tx,
        })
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
        let mut guard = self.store.lock().await;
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

    use super::{CoreHandle, RefreshSignal};
    use crate::credentials::{
        CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString,
    };
    use crate::domain::{AccountId, AddAccountRequest, EnvelopeFromMode, ProviderKind, TlsMode};
    use crate::error::{CoreError, StorageErrorKind};
    use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use crate::storage_paths::AppPaths;

    struct StubImap {
        recorded: StdMutex<Vec<ConnectionParams>>,
        result: Result<(), CoreError>,
    }

    impl StubImap {
        fn ok() -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: Ok(()),
            }
        }

        fn err(err: CoreError) -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: Err(err),
            }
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
            let res = self.result.clone();
            Box::pin(async move { res })
        }
    }

    struct StubSmtp {
        recorded: StdMutex<Vec<ConnectionParams>>,
        result: Result<(), CoreError>,
    }

    impl StubSmtp {
        fn ok() -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: Ok(()),
            }
        }

        fn err(err: CoreError) -> Self {
            Self {
                recorded: StdMutex::new(Vec::new()),
                result: Err(err),
            }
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
            let res = self.result.clone();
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
}
