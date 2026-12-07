use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use rusqlite::Connection as SyncConnection;

use super::{PausingImap, StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, ProviderKind, TlsMode, UpdateAccountConnectionRequest};
use crate::error::{CoreError, StorageErrorKind};
use crate::net::{BoxFuture, ConnectionParams, ImapBackend};
use crate::service::{CoreEvent, CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

struct BlockingSecretWriteStore {
    inner: InMemoryCredentialStore,
    block_secret: &'static str,
    started: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl CredentialStore for BlockingSecretWriteStore {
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

    fn get(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<SecretString, CoreError> {
        self.inner.get(account_id, slot)
    }

    fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
        self.inner.delete(account_id, slot)
    }
}

#[tokio::test]
async fn update_account_connection_mid_write_cancellation_restores_previous_secrets() {
    let root = std::env::temp_dir().join(format!("m41l-upd-midwrite-{}", AccountId::new_v7()));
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
    assert_eq!(
        core.snapshot().await.expect("snap").accounts[0].display_name,
        "M41"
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
    assert_eq!(
        control_rx.recv().await,
        Some(CoreEvent::AccountUpdated(acct_id))
    );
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
            if secret.expose_secret() == "second-temp-pw" && !self.release.load(Ordering::SeqCst) {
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
    assert!(
        started.load(Ordering::SeqCst),
        "first edit must hold keyring_edit_lock"
    );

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

    // Cancel first edit while blocked; handle_2 must remain blocked until drop-triggered rollback finishes.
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
    let err_2 = handle_2
        .await
        .expect("join second")
        .expect_err("second fails db");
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
    assert_eq!(
        core.snapshot().await.expect("snap").accounts[0].display_name,
        "M41"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn test_account_connection_and_blank_edit_serialize_with_concurrent_password_rotation() {
    let root = std::env::temp_dir().join(format!("m41l-conc-read-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));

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
    let creds = Arc::new(BlockingSecretWriteStore {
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
    assert_eq!(
        test_imap_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
    let test_smtp_calls = smtp.calls();
    assert_eq!(test_smtp_calls.len(), 1);
    assert_eq!(
        test_smtp_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );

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
    let root_a = std::env::temp_dir().join(format!("m41l-shut-pre-{}", AccountId::new_v7()));
    let paths_a = AppPaths::from_root(root_a.join("m41-mail"));
    let creds_a = Arc::new(InMemoryCredentialStore::new());
    let imap_entered = Arc::new(tokio::sync::Notify::new());
    let imap_release = Arc::new(tokio::sync::Notify::new());
    let imap_a = Arc::new(PausingImap::new(
        Arc::clone(&imap_entered),
        Arc::clone(&imap_release),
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
    let added_a = core_a
        .add_account(valid_icloud_request())
        .await
        .expect("seed a");

    imap_a.pause_next.store(true, Ordering::SeqCst);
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
    imap_entered.notified().await;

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
    let root_b = std::env::temp_dir().join(format!("m41l-shut-mid-{}", AccountId::new_v7()));
    let paths_b = AppPaths::from_root(root_b.join("m41-mail"));
    let started_b = Arc::new(AtomicBool::new(false));
    let release_b = Arc::new(AtomicBool::new(false));
    let creds_b = Arc::new(BlockingSecretWriteStore {
        inner: InMemoryCredentialStore::new(),
        block_secret: "mid-write-pw",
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
