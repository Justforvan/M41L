use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::Connection as SyncConnection;
use tokio::sync::{Mutex, Notify, mpsc};

use super::{CountingCreds, PausingImap, StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, ProviderKind, TlsMode, UpdateAccountConnectionRequest};
use crate::error::CoreError;
use crate::net::BoxFuture;
use crate::service::{AccountRemovalHook, CoreEvent, CoreHandle};
use crate::storage_paths::AppPaths;

#[tokio::test]
async fn update_account_connection_concurrent_removal_before_first_keyring_read_returns_account_not_found() {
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
async fn update_account_connection_concurrent_removal_during_verification_aborts_without_keyring_writes() {
    let root = std::env::temp_dir().join(format!("m41l-rm-post-verify-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(CountingCreds::new());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let imap = Arc::new(PausingImap::new(Arc::clone(&entered), Arc::clone(&release)));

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
async fn update_account_connection_serialized_with_confirm_remove_account_never_emits_updated_after_removed() {
    struct AssertUpdatedQueuedHook {
        expected_account: AccountId,
        control_rx: Arc<Mutex<mpsc::UnboundedReceiver<CoreEvent>>>,
        saw_updated_before_step_1: Arc<AtomicBool>,
    }

    impl AccountRemovalHook for AssertUpdatedQueuedHook {
        fn stop_and_drop_account<'a>(&'a self, _account_id: &'a AccountId) -> BoxFuture<'a, ()> {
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
