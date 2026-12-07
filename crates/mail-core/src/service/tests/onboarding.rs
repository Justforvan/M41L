use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::Connection as SyncConnection;
use tokio::sync::Notify;

use super::{CountingCreds, PausingImap, StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, AddAccountRequest, EnvelopeFromMode, ProviderKind, TlsMode};
use crate::error::{CoreError, StorageErrorKind};
use crate::service::{CoreEvent, CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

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

    let core = CoreHandle::boot_with_ports(paths, creds.clone(), imap.clone(), smtp.clone())
        .await
        .expect("boot");

    let mut req = valid_icloud_request();
    req.imap_username = String::from("   ");
    let err = core
        .add_account(req)
        .await
        .expect_err("must fail validation");
    assert_eq!(err, CoreError::Validation("IMAP username is required"));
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

    let res = core
        .add_account(valid_icloud_request())
        .await
        .expect_err("imap fail");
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

    let res2 = core2
        .add_account(valid_icloud_request())
        .await
        .expect_err("smtp fail");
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
    assert!(
        creds.is_empty(),
        "imap_pass must be rolled back on smtp_pass failure"
    );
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
        .query_row(
            "SELECT default_account_id FROM app_settings WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .expect("default_account_id");
    drop(conn);

    assert_eq!(acct_count, 0, "accounts insert must roll back atomically");
    assert_eq!(ident_count, 0, "sender_identities must remain empty");
    assert!(
        default_acct.is_none(),
        "default_account_id must remain NULL"
    );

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
    assert_eq!(
        creds.len(),
        2,
        "keyring slots should be written before cancellation"
    );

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
    assert!(
        started.load(Ordering::SeqCst),
        "ImapPass write should have started"
    );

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
    assert!(
        set_returned.load(Ordering::SeqCst),
        "ImapPass write should have completed"
    );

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
    assert!(
        core.store.try_lock().is_err(),
        "commit task should hold store lock"
    );

    // Abort caller future while SQLite commit is in flight, then release the external SQLite lock.
    handle.abort();
    let _ = handle.await;
    lock_conn.execute_batch("ROLLBACK;").expect("release lock");
    drop(lock_conn);

    // Wait for the uncancelled commit task to finish and release core.store.
    let _guard = core.store.lock().await;
    drop(_guard);

    let snap = core.snapshot().await.expect("snap");
    assert_eq!(
        snap.accounts.len(),
        1,
        "SQLite commit should complete cleanly"
    );
    let acct_id = &snap.accounts[0].account_id;
    assert_eq!(
        creds.len(),
        2,
        "committed account must keep both keyring slots"
    );
    assert!(creds.get(acct_id, CredentialSlot::ImapPass).is_ok());
    assert!(creds.get(acct_id, CredentialSlot::SmtpPass).is_ok());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn add_account_persists_trimmed_fields_default_identity_settings_keyring_and_emits_refresh() {
    let root = std::env::temp_dir().join(format!("m41l-add-ok-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());

    let core = CoreHandle::boot_with_ports(paths, creds.clone(), imap.clone(), smtp.clone())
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
    assert_eq!(
        imap_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );

    let smtp_calls = smtp.calls();
    assert_eq!(smtp_calls.len(), 1);
    assert_eq!(smtp_calls[0].host, "smtp.mail.me.com");
    assert_eq!(smtp_calls[0].port, 587);
    assert_eq!(smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(smtp_calls[0].username, "alice@icloud.com");
    assert_eq!(
        smtp_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );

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
    assert_eq!(
        snap.settings.default_account_id,
        Some(summary.account_id.clone())
    );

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
async fn add_account_shutdown_serialization_and_rollback_before_shutdown_returns() {
    // (a) shutdown() while paused in IMAP verification returns core_shut_down with 0 CredentialStore::set calls.
    let root_a = std::env::temp_dir().join(format!("m41l-add-shut-a-{}", AccountId::new_v7()));
    let paths_a = AppPaths::from_root(root_a.join("m41-mail"));
    let creds_a = Arc::new(CountingCreds::new());
    let entered_a = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let imap_a = Arc::new(PausingImap::new(
        Arc::clone(&entered_a),
        Arc::clone(&release_a),
    ));
    let core_a = Arc::new(
        CoreHandle::boot_with_ports(
            paths_a,
            creds_a.clone(),
            imap_a.clone(),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot a"),
    );

    imap_a.pause_next.store(true, Ordering::SeqCst);
    let core_a_bg = Arc::clone(&core_a);
    let add_a = tokio::spawn(async move { core_a_bg.add_account(valid_icloud_request()).await });
    entered_a.notified().await;

    core_a.shutdown().await.expect("shutdown a");
    release_a.notify_one();
    assert_eq!(
        add_a.await.expect("join a").unwrap_err(),
        CoreError::Runtime {
            op: "add_account",
            reason: "core_shut_down",
        }
    );
    assert_eq!(creds_a.set_calls.load(Ordering::SeqCst), 0);
    assert!(creds_a.inner.is_empty());

    // Subsequent add_account after shutdown rejects at entry before invoking IMAP verify.
    let calls_before = imap_a.calls.load(Ordering::SeqCst);
    assert_eq!(
        core_a
            .add_account(valid_icloud_request())
            .await
            .unwrap_err(),
        CoreError::Runtime {
            op: "add_account",
            reason: "core_shut_down",
        }
    );
    assert_eq!(imap_a.calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(creds_a.set_calls.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&root_a);

    // (b) mid-keyring-write cancellation blocks shutdown() until both CredMan slots are deleted.
    struct BlockingMidWriteAddStore {
        inner: InMemoryCredentialStore,
        started: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        deleted_imap: Arc<AtomicBool>,
        deleted_smtp: Arc<AtomicBool>,
    }

    impl CredentialStore for BlockingMidWriteAddStore {
        fn set(
            &self,
            account_id: &AccountId,
            slot: CredentialSlot,
            secret: &SecretString,
        ) -> Result<(), CoreError> {
            self.inner.set(account_id, slot, secret)?;
            if slot == CredentialSlot::ImapPass {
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
            match slot {
                CredentialSlot::ImapPass => self.deleted_imap.store(true, Ordering::SeqCst),
                CredentialSlot::SmtpPass => self.deleted_smtp.store(true, Ordering::SeqCst),
            }
            self.inner.delete(account_id, slot)
        }
    }

    let root_b = std::env::temp_dir().join(format!("m41l-add-shut-b-{}", AccountId::new_v7()));
    let paths_b = AppPaths::from_root(root_b.join("m41-mail"));
    let started_b = Arc::new(AtomicBool::new(false));
    let release_b = Arc::new(AtomicBool::new(false));
    let deleted_imap_b = Arc::new(AtomicBool::new(false));
    let deleted_smtp_b = Arc::new(AtomicBool::new(false));
    let creds_b = Arc::new(BlockingMidWriteAddStore {
        inner: InMemoryCredentialStore::new(),
        started: Arc::clone(&started_b),
        release: Arc::clone(&release_b),
        deleted_imap: Arc::clone(&deleted_imap_b),
        deleted_smtp: Arc::clone(&deleted_smtp_b),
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

    let core_b_add = Arc::clone(&core_b);
    let add_b = tokio::spawn(async move { core_b_add.add_account(valid_icloud_request()).await });
    for _ in 0..100 {
        if started_b.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(started_b.load(Ordering::SeqCst));

    let core_b_shut = Arc::clone(&core_b);
    let shut_b = tokio::spawn(async move { core_b_shut.shutdown().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !shut_b.is_finished(),
        "shutdown must wait while add_account writes keyring"
    );

    add_b.abort();
    let _ = add_b.await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !shut_b.is_finished(),
        "shutdown must remain blocked until cancelled add_account rollback deletes both slots"
    );
    release_b.store(true, Ordering::SeqCst);

    shut_b
        .await
        .expect("join shut b")
        .expect("shutdown b succeeds after rollback");
    assert!(creds_b.inner.is_empty());
    assert!(deleted_imap_b.load(Ordering::SeqCst));
    assert!(deleted_smtp_b.load(Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(&root_b);

    // (c) SQLite commit failure blocks shutdown() until both CredMan slots are deleted before Ok(()).
    struct BlockingDeleteStore {
        inner: InMemoryCredentialStore,
        delete_started: Arc<AtomicBool>,
        release_delete: Arc<AtomicBool>,
        deleted_imap: Arc<AtomicBool>,
        deleted_smtp: Arc<AtomicBool>,
    }

    impl CredentialStore for BlockingDeleteStore {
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

        fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
            if slot == CredentialSlot::ImapPass {
                self.delete_started.store(true, Ordering::SeqCst);
                while !self.release_delete.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.deleted_imap.store(true, Ordering::SeqCst);
            } else {
                self.deleted_smtp.store(true, Ordering::SeqCst);
            }
            self.inner.delete(account_id, slot)
        }
    }

    let root_c = std::env::temp_dir().join(format!("m41l-add-shut-c-{}", AccountId::new_v7()));
    let paths_c = AppPaths::from_root(root_c.join("m41-mail"));
    let delete_started = Arc::new(AtomicBool::new(false));
    let release_delete = Arc::new(AtomicBool::new(false));
    let deleted_imap_c = Arc::new(AtomicBool::new(false));
    let deleted_smtp_c = Arc::new(AtomicBool::new(false));
    let creds_c = Arc::new(BlockingDeleteStore {
        inner: InMemoryCredentialStore::new(),
        delete_started: Arc::clone(&delete_started),
        release_delete: Arc::clone(&release_delete),
        deleted_imap: Arc::clone(&deleted_imap_c),
        deleted_smtp: Arc::clone(&deleted_smtp_c),
    });
    let core_c = Arc::new(
        CoreHandle::boot_with_ports(
            paths_c.clone(),
            creds_c.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot c"),
    );

    {
        let conn = SyncConnection::open(paths_c.db_path()).expect("open db c");
        conn.execute_batch(
            "CREATE TRIGGER fail_identity_for_shutdown BEFORE INSERT ON sender_identities
             BEGIN
                 SELECT RAISE(ABORT, 'simulated failure');
             END;",
        )
        .expect("install trigger c");
    }

    let core_c_add = Arc::clone(&core_c);
    let add_c = tokio::spawn(async move { core_c_add.add_account(valid_icloud_request()).await });
    for _ in 0..100 {
        if delete_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        delete_started.load(Ordering::SeqCst),
        "SQLite failure must trigger CredMan delete"
    );

    let core_c_shut = Arc::clone(&core_c);
    let shut_c = tokio::spawn(async move { core_c_shut.shutdown().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !shut_c.is_finished(),
        "shutdown must block until SQLite-failure CredMan rollback finishes"
    );

    release_delete.store(true, Ordering::SeqCst);
    shut_c
        .await
        .expect("join shut c")
        .expect("shutdown c succeeds after rollback");
    assert!(creds_c.inner.is_empty());
    assert!(deleted_imap_c.load(Ordering::SeqCst));
    assert!(deleted_smtp_c.load(Ordering::SeqCst));

    assert_eq!(
        add_c.await.expect("join add c").unwrap_err(),
        CoreError::Storage {
            op: "insert_account_with_default_identity",
            kind: StorageErrorKind::ConstraintViolation,
        }
    );
    let _ = std::fs::remove_dir_all(&root_c);
}

#[tokio::test]
async fn core_handle_boot_initializes_real_ports_and_shuts_down_cleanly() {
    struct TempDirCleanup(std::path::PathBuf);

    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root = std::env::temp_dir().join(format!("m41l-real-boot-{}", AccountId::new_v7()));
    let _cleanup = TempDirCleanup(root.clone());
    let paths = AppPaths::from_root(root.join("m41-mail"));

    let core = CoreHandle::boot(paths.clone())
        .await
        .expect("boot core with real ports");
    assert_eq!(core.paths(), &paths);

    let mut control_rx = core
        .take_control_receiver()
        .await
        .expect("control receiver available");
    assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

    let snap = core.snapshot().await.expect("initial snapshot");
    assert!(snap.accounts.is_empty());

    core.shutdown().await.expect("shutdown real core");
    drop(core);
}
