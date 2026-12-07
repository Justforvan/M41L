use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection as SyncConnection;

use super::{StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, AccountPreferenceUpdate, SenderIdentityId};
use crate::error::CoreError;
use crate::service::{CoreEvent, CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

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
    assert_eq!(
        after_promote_del.sender_identities[0].identity_id,
        orig_ident
    );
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
    assert!(
        core.store.try_lock().is_err(),
        "commit task should hold store lock"
    );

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
    // on external lock); concurrent confirm_remove_account waits on keyring_edit_lock so
    // AccountUpdated is always emitted strictly before AccountRemoved.
    let acct1 = core
        .add_account(valid_icloud_request())
        .await
        .expect("add 1");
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
    assert!(
        core.store.try_lock().is_err(),
        "preference write must hold store"
    );

    let core_rm = Arc::clone(&core);
    let acct1_rm = acct1.account_id.clone();
    let rm_task = tokio::spawn(async move { core_rm.confirm_remove_account(&acct1_rm).await });
    tokio::time::sleep(Duration::from_millis(20)).await;

    lock_conn
        .execute_batch("COMMIT;")
        .expect("release external lock");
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
    // removal commits first, preference update returns Account not found, and zero AccountUpdated fires.
    let acct2 = core
        .add_account(valid_icloud_request())
        .await
        .expect("add 2");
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
    assert!(
        control_rx.try_recv().is_err(),
        "AccountUpdated must never follow AccountRemoved"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
