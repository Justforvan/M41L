use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection as SyncConnection;

use super::{StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, ProviderKind, TlsMode, UpdateAccountConnectionRequest};
use crate::error::{CoreError, StorageErrorKind};
use crate::service::{CoreEvent, CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

#[tokio::test]
async fn test_account_connection_happy_path_missing_credentials_and_auth_or_tls_failure() {
    let root = std::env::temp_dir().join(format!("m41l-test-conn-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());

    let core = CoreHandle::boot_with_ports(paths, creds.clone(), imap.clone(), smtp.clone())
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
    assert_eq!(
        imap_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
    assert_eq!(smtp_calls.len(), 1);
    assert_eq!(smtp_calls[0].host, "smtp.mail.me.com");
    assert_eq!(smtp_calls[0].port, 587);
    assert_eq!(smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(smtp_calls[0].username, "alice@icloud.com");
    assert_eq!(
        smtp_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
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
    assert!(
        imap.calls().is_empty(),
        "missing smtp_pass must abort before IMAP probe"
    );
    assert!(
        smtp.calls().is_empty(),
        "missing smtp_pass must abort before SMTP probe"
    );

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

    let core = CoreHandle::boot_with_ports(paths, creds.clone(), imap.clone(), smtp.clone())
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
        core.update_account_connection(unknown_req)
            .await
            .unwrap_err(),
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

    // Validation failure (blank IMAP username) blocks network/keyring/DB.
    let invalid_req = UpdateAccountConnectionRequest {
        account_id: added.account_id.clone(),
        provider_kind: ProviderKind::ICloud,
        display_name: String::from("M41"),
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("   "),
        imap_password: None,
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("alice@custom.example"),
        smtp_password: None,
    };
    assert_eq!(
        core.update_account_connection(invalid_req)
            .await
            .unwrap_err(),
        CoreError::Validation("IMAP username is required")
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
    assert_eq!(
        blank_imap_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
    assert_eq!(blank_smtp_calls.len(), 1);
    assert_eq!(blank_smtp_calls[0].host, "smtp.mail.me.com");
    assert_eq!(blank_smtp_calls[0].port, 587);
    assert_eq!(blank_smtp_calls[0].tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(blank_smtp_calls[0].username, "alice2@icloud.com");
    assert_eq!(
        blank_smtp_calls[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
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
    assert_eq!(
        core.snapshot().await.expect("snap").accounts[0].display_name,
        "M41"
    );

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
    let handle = tokio::spawn(async move { core_bg.update_account_connection(cancel_req).await });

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
    assert_eq!(
        core.snapshot().await.expect("snap").accounts[0].display_name,
        "M41"
    );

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
    // and restores the previously-present slot.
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
async fn update_account_connection_single_slot_password_update_and_untouched_slot_rollback() {
    let root = std::env::temp_dir().join(format!("m41l-single-slot-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());

    let core =
        CoreHandle::boot_with_ports(paths.clone(), creds.clone(), imap.clone(), smtp.clone())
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
    assert_eq!(
        smtp.calls()[0].password.expose_secret(),
        "abcd-efgh-ijkl-mnop"
    );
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
