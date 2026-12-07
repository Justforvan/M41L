use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use rusqlite::Connection as SyncConnection;
use tokio::sync::Notify;

use super::{PausingHook, StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, DraftId, DraftPrefill, OutboxId, ProviderKind,
    SaveDraftRequest, TlsMode, UpdateAccountConnectionRequest,
};
use crate::error::{CoreError, StorageErrorKind};
use crate::net::BoxFuture;
use crate::service::{AccountRemovalHook, CoreEvent, CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

#[tokio::test]
async fn confirm_remove_account_executes_strict_five_step_barrier_in_order() {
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
        fn stop_and_drop_account<'a>(&'a self, account_id: &'a AccountId) -> BoxFuture<'a, ()> {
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

        fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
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
            assert_eq!(
                acct_count, 0,
                "SQLite account must be deleted before Step 3"
            );
            assert_eq!(
                ident_count, 0,
                "sender_identities must cascade before Step 3"
            );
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
        assert!(
            !dir.exists(),
            "A blob dir {} must be purged in Step 4",
            dir.display()
        );
    }
    for dir in paths.account_blob_dirs(&acct_b.account_id) {
        assert!(dir.join("keep.eml").exists(), "B blob dir must stay intact");
    }
    assert!(
        inner_creds
            .get(&acct_a.account_id, CredentialSlot::ImapPass)
            .is_err()
    );
    assert!(
        inner_creds
            .get(&acct_a.account_id, CredentialSlot::SmtpPass)
            .is_err()
    );
    assert!(
        inner_creds
            .get(&acct_b.account_id, CredentialSlot::ImapPass)
            .is_ok()
    );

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

        fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
            if slot == CredentialSlot::ImapPass && self.fail_imap_delete.load(Ordering::SeqCst) {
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
    let acct1 = core
        .add_account(valid_icloud_request())
        .await
        .expect("add 1");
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
    let acct2 = core
        .add_account(valid_icloud_request())
        .await
        .expect("add 2");
    creds.fail_imap_delete.store(true, Ordering::SeqCst);
    creds.smtp_deleted.store(false, Ordering::SeqCst);
    core.confirm_remove_account(&acct2.account_id)
        .await
        .expect("removal completes despite imap delete warning");
    assert!(
        creds.smtp_deleted.load(Ordering::SeqCst),
        "smtp_pass delete must still be attempted"
    );
    assert!(
        creds
            .inner
            .get(&acct2.account_id, CredentialSlot::SmtpPass)
            .is_err()
    );
    assert_eq!(
        control_rx.recv().await,
        Some(CoreEvent::AccountRemoved(acct2.account_id))
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn confirm_remove_account_sqlite_failure_unfences_and_skips_steps_3_to_5() {
    struct RecordingResumeHook {
        core_ref: Arc<OnceLock<Weak<CoreHandle>>>,
        stopped: Arc<StdMutex<Vec<AccountId>>>,
        resumed: Arc<StdMutex<Vec<AccountId>>>,
    }

    impl AccountRemovalHook for RecordingResumeHook {
        fn stop_and_drop_account<'a>(&'a self, account_id: &'a AccountId) -> BoxFuture<'a, ()> {
            self.stopped.lock().expect("lock").push(account_id.clone());
            Box::pin(async {})
        }

        fn resume_account<'a>(&'a self, account_id: &'a AccountId) -> BoxFuture<'a, ()> {
            let core_ref = Arc::clone(&self.core_ref);
            let resumed = Arc::clone(&self.resumed);
            let acct = account_id.clone();
            Box::pin(async move {
                let core = core_ref
                    .get()
                    .and_then(Weak::upgrade)
                    .expect("core alive during resume_account");
                core.inspect_account_removal(&acct)
                    .await
                    .expect("account must already be unfenced when resume_account runs");
                resumed.lock().expect("lock").push(acct);
            })
        }
    }

    let root = std::env::temp_dir().join(format!("m41l-rm-dbfail-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let core_ref = Arc::new(OnceLock::new());
    let stopped = Arc::new(StdMutex::new(Vec::new()));
    let resumed = Arc::new(StdMutex::new(Vec::new()));

    let core = Arc::new(
        CoreHandle::boot_with_ports_and_hook(
            paths.clone(),
            creds.clone(),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
            Arc::new(RecordingResumeHook {
                core_ref: Arc::clone(&core_ref),
                stopped: Arc::clone(&stopped),
                resumed: Arc::clone(&resumed),
            }),
        )
        .await
        .expect("boot"),
    );
    let _ = core_ref.set(Arc::downgrade(&core));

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

    // Step 1 ran and Step 2 failure unfenced before invoking resume_account.
    assert_eq!(
        *stopped.lock().expect("lock"),
        vec![acct.account_id.clone()]
    );
    assert_eq!(
        *resumed.lock().expect("lock"),
        vec![acct.account_id.clone()]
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
    assert!(
        control_rx.try_recv().is_err(),
        "AccountRemoved must not be emitted"
    );
    assert!(
        refresh_rx.try_recv().is_err(),
        "SnapshotChanged must not be emitted"
    );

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

    let acct_a = core
        .add_account(valid_icloud_request())
        .await
        .expect("add A");
    let mut req_b = valid_icloud_request();
    req_b.display_name = String::from("Sibling");
    req_b.from_email = String::from("sibling@m41domain.example");
    let acct_b = core.add_account(req_b).await.expect("add B");

    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(acct_a.account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("seed fenced draft");
    let draft_request = |draft_id: DraftId| SaveDraftRequest {
        draft_id,
        account_id: acct_a.account_id.clone(),
        sender_identity_id: None,
        to_addrs: vec![String::from("fenced@example.test")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: String::from("Fenced draft"),
        body_text: String::from("Fenced body"),
    };
    core.save_draft(draft_request(draft_id.clone()))
        .await
        .expect("seed fenced draft body");

    let outbox_id = OutboxId::new_v7();
    {
        let acct = acct_a.account_id.as_str().to_owned();
        let oid = outbox_id.as_str().to_owned();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_fenced_outbox", move |conn| {
                conn.execute(
                    "INSERT INTO outbox_items ( \
                        outbox_id, account_id, from_display_name, from_email, \
                        rfc_message_id, subject, state, eml_blob_path, \
                        created_at, created_at_ms, updated_at, updated_at_ms \
                     ) VALUES (?1, ?2, 'Me', 'alice@icloud.com', \
                        'fenced@example.test', 'Fenced outbox', 'failed', \
                        'outbox_blobs/missing/sent.eml', \
                        '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000)",
                    rusqlite::params![oid, acct],
                )?;
                Ok(())
            })
            .await
            .expect("seed fenced outbox row");
    }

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
    assert_eq!(
        core.triage_thread(
            &acct_a.account_id,
            &crate::domain::ThreadId::new_v7(),
            crate::domain::StandardFolder::Inbox,
            crate::domain::ThreadTriageAction::SetRead(true),
        )
        .await
        .unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    let counts_before =
        fenced_draft_and_outbox_counts(core.paths().db_path().as_path(), &acct_a.account_id);
    assert_eq!(
        core.send_draft(draft_request(draft_id.clone()))
            .await
            .unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        core.create_draft(
            DraftId::new_v7(),
            Some(acct_a.account_id.clone()),
            DraftPrefill::Compose,
        )
        .await
        .unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        core.save_draft(draft_request(draft_id.clone()))
            .await
            .unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        core.retry_outbox_item(&outbox_id).await.unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        core.discard_outbox_item(&outbox_id).await.unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        core.edit_outbox_item(&outbox_id).await.unwrap_err(),
        CoreError::Validation("Account removal in progress")
    );
    assert_eq!(
        fenced_draft_and_outbox_counts(core.paths().db_path().as_path(), &acct_a.account_id),
        counts_before,
        "fenced draft and outbox commands must not mutate state"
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
            Arc::new(PausingHook {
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
    assert!(
        creds.is_empty(),
        "credentials must be deleted with zero orphans"
    );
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

    sd_task
        .await
        .expect("join final sd")
        .expect("final shutdown");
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

    assert!(
        sentinel.exists(),
        "sentinel behind junction must never be deleted"
    );
    assert!(
        !draft_dir.exists(),
        "real sibling draft_blobs must be purged"
    );
    assert!(
        !outbox_dir.exists(),
        "real sibling outbox_blobs must be purged"
    );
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

fn fenced_draft_and_outbox_counts(db_path: &std::path::Path, account_id: &AccountId) -> (i64, i64) {
    let conn = SyncConnection::open(db_path).expect("open counts db");
    let drafts = conn
        .query_row(
            "SELECT COUNT(*) FROM local_drafts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )
        .expect("count drafts");
    let outbox = conn
        .query_row(
            "SELECT COUNT(*) FROM outbox_items WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )
        .expect("count outbox");
    (drafts, outbox)
}
