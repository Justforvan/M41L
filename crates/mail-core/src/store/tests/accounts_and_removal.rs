use rusqlite::Connection as SyncConnection;

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, EnvelopeFromMode, ProviderKind, SenderIdentityId,
    SyncInterval, TlsMode,
};
use crate::error::{CoreError, StorageErrorKind};
use crate::store::{NewAccountRecord, SqliteStore, UpdateAccountConnectionRecord};

async fn assert_pref_err(
    store: &SqliteStore,
    acct: &AccountId,
    update: AccountPreferenceUpdate,
    expected: CoreError,
) {
    assert_eq!(
        store
            .apply_account_preference_update(acct, update)
            .await
            .unwrap_err(),
        expected
    );
}

#[tokio::test]
async fn update_account_connection_preserves_identities_and_quirks_or_applies_new_provider_defaults()
 {
    let (root, paths) = temp_paths("update-conn");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct_id = AccountId::new_v7();
    let ident_id = SenderIdentityId::new_v7();
    let inserted = store
        .insert_account_with_default_identity(NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: ident_id.clone(),
            display_name: String::from("Personal"),
            identity_display_name: String::from("Personal"),
            from_email: String::from("hello@m41domain.example"),
            provider_kind: ProviderKind::ICloud,
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            auto_saves_sent: true,
            envelope_from_mode: EnvelopeFromMode::SmtpAuthUser,
            sync_interval: SyncInterval::Minutes15,
            notifications_enabled: false,
        })
        .await
        .expect("insert account");
    assert_eq!(inserted.envelope_from_mode, EnvelopeFromMode::SmtpAuthUser);

    assert!(
        store
            .load_account_summary(&AccountId::new_v7())
            .await
            .expect("missing lookup")
            .is_none()
    );
    assert_eq!(
        store
            .load_account_summary(&acct_id)
            .await
            .expect("existing lookup")
            .expect("some summary"),
        inserted
    );

    // Same provider_kind preserves existing envelope_from_mode/auto_saves_sent and sender_identities.
    let same_provider = store
        .update_account_connection(UpdateAccountConnectionRecord {
            account_id: acct_id.clone(),
            display_name: String::from("Personal Updated"),
            provider_kind: ProviderKind::ICloud,
            imap_host: String::from("imap2.mail.me.com"),
            imap_port: 1993,
            imap_tls_mode: TlsMode::RequiredStartTls,
            imap_username: String::from("alice-new"),
            smtp_host: String::from("smtp2.mail.me.com"),
            smtp_port: 2587,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("alice2@icloud.com"),
        })
        .await
        .expect("update same provider");
    assert_eq!(same_provider.display_name, "Personal Updated");
    assert_eq!(same_provider.imap_host, "imap2.mail.me.com");
    assert_eq!(same_provider.imap_port, 1993);
    assert_eq!(same_provider.imap_tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(same_provider.imap_username, "alice-new");
    assert_eq!(same_provider.smtp_host, "smtp2.mail.me.com");
    assert_eq!(same_provider.smtp_port, 2587);
    assert_eq!(same_provider.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(same_provider.smtp_username, "alice2@icloud.com");
    assert!(same_provider.auto_saves_sent);
    assert_eq!(
        same_provider.envelope_from_mode,
        EnvelopeFromMode::SmtpAuthUser
    );
    assert_eq!(same_provider.sync_interval, SyncInterval::Minutes15);
    assert!(!same_provider.notifications_enabled);
    assert_eq!(same_provider.sender_identities.len(), 1);
    assert_eq!(same_provider.sender_identities[0].identity_id, ident_id);
    assert_eq!(
        same_provider.sender_identities[0].email_address,
        "hello@m41domain.example"
    );
    assert_eq!(
        store
            .load_account_summary(&acct_id)
            .await
            .expect("round-trip same provider")
            .expect("some summary"),
        same_provider
    );

    // Switching provider_kind applies preset_for(Fastmail) defaults while still preserving sender_identities.
    let switched = store
        .update_account_connection(UpdateAccountConnectionRecord {
            account_id: acct_id.clone(),
            display_name: String::from("Fastmail"),
            provider_kind: ProviderKind::Fastmail,
            imap_host: String::from("imap.fastmail.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice@fastmail.fm"),
            smtp_host: String::from("smtp.fastmail.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("alice@fastmail.fm"),
        })
        .await
        .expect("switch provider");
    assert_eq!(switched.provider_kind, ProviderKind::Fastmail);
    assert_eq!(switched.smtp_host, "smtp.fastmail.com");
    assert_eq!(switched.smtp_port, 465);
    assert_eq!(switched.smtp_tls_mode, TlsMode::ImplicitTls);
    assert!(!switched.auto_saves_sent);
    assert_eq!(
        switched.envelope_from_mode,
        EnvelopeFromMode::SenderIdentity
    );
    assert_eq!(switched.sender_identities.len(), 1);
    assert_eq!(switched.sender_identities[0].identity_id, ident_id);
    assert_eq!(
        store
            .load_account_summary(&acct_id)
            .await
            .expect("round-trip switched provider")
            .expect("some summary"),
        switched
    );

    // Unknown account_id returns Validation("Account not found").
    let missing = store
        .update_account_connection(UpdateAccountConnectionRecord {
            account_id: AccountId::new_v7(),
            display_name: String::from("Ghost"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("u"),
            smtp_host: String::from("smtp.example.test"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("u"),
        })
        .await
        .expect_err("unknown account must fail");
    assert_eq!(missing, CoreError::Validation("Account not found"));

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn apply_account_preference_update_enforces_identity_invariants_atomically() {
    let (root, paths) = temp_paths("ident-prefs");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");

    let acct_a = AccountId::new_v7();
    let ident_a1 = SenderIdentityId::new_v7();
    let acct_b = AccountId::new_v7();
    let ident_b1 = SenderIdentityId::new_v7();

    for (acct_id, ident_id, email) in [
        (&acct_a, &ident_a1, "primary@domain-a.example"),
        (&acct_b, &ident_b1, "primary@domain-b.example"),
    ] {
        store
            .insert_account_with_default_identity(NewAccountRecord {
                account_id: acct_id.clone(),
                default_identity_id: ident_id.clone(),
                display_name: String::from("User"),
                identity_display_name: String::from("User"),
                from_email: email.to_owned(),
                provider_kind: ProviderKind::ICloud,
                imap_host: String::from("imap.mail.me.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("login-user"),
                smtp_host: String::from("smtp.mail.me.com"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("login-user@icloud.com"),
                auto_saves_sent: true,
                envelope_from_mode: EnvelopeFromMode::SenderIdentity,
                sync_interval: SyncInterval::Minutes5,
                notifications_enabled: true,
            })
            .await
            .expect("seed account");
    }

    // Unknown account_id rejected across all preference mutations before touching sender_identities.
    let unknown_acct = AccountId::new_v7();
    assert_pref_err(
        &store,
        &unknown_acct,
        AccountPreferenceUpdate::AddSenderIdentity {
            display_name: String::from("Ghost"),
            email_address: String::from("ghost@custom.example"),
        },
        CoreError::Validation("Account not found"),
    )
    .await;
    assert_pref_err(
        &store,
        &unknown_acct,
        AccountPreferenceUpdate::SetDefaultSenderIdentity {
            identity_id: ident_a1.clone(),
        },
        CoreError::Validation("Account not found"),
    )
    .await;
    assert_pref_err(
        &store,
        &unknown_acct,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a1.clone(),
            promote_default_to: None,
        },
        CoreError::Validation("Account not found"),
    )
    .await;

    // Cannot delete sole sender identity.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a1.clone(),
            promote_default_to: None,
        },
        CoreError::Validation("Cannot delete sole sender identity"),
    )
    .await;

    // Add non-default custom-domain identity without mutating auth usernames.
    let added = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::AddSenderIdentity {
                display_name: String::from("  Support  "),
                email_address: String::from(" support@custom.example "),
            },
        )
        .await
        .expect("add identity");
    assert_eq!(added.imap_username, "login-user");
    assert_eq!(added.smtp_username, "login-user@icloud.com");
    assert_eq!(added.sender_identities.len(), 2);
    assert!(added.sender_identities[0].is_default);
    assert_eq!(added.sender_identities[0].identity_id, ident_a1);
    let ident_a2 = added.sender_identities[1].identity_id.clone();
    assert!(!added.sender_identities[1].is_default);
    assert_eq!(added.sender_identities[1].display_name, "Support");
    assert_eq!(
        added.sender_identities[1].email_address,
        "support@custom.example"
    );

    // Cross-account or unknown identity_id rejected on SetDefaultSenderIdentity.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::SetDefaultSenderIdentity {
            identity_id: ident_b1.clone(),
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::SetDefaultSenderIdentity {
            identity_id: SenderIdentityId::new_v7(),
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;

    // Cross-account and unknown DeleteSenderIdentity rejected leaving acct_b untouched.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_b1.clone(),
            promote_default_to: None,
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: SenderIdentityId::new_v7(),
            promote_default_to: None,
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;
    let acct_b_summary = store
        .load_account_summary(&acct_b)
        .await
        .expect("load acct_b")
        .expect("acct_b exists");
    assert_eq!(acct_b_summary.sender_identities.len(), 1);
    assert_eq!(acct_b_summary.sender_identities[0].identity_id, ident_b1);
    assert!(acct_b_summary.sender_identities[0].is_default);

    // Mid-transaction trigger failure on promoting default proves write_immediate_core rolls back
    // cleanly on BOTH SetDefaultSenderIdentity and default DeleteSenderIdentity + promote.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db for trigger");
        conn.execute_batch(
            "CREATE TRIGGER fail_promote_default BEFORE UPDATE ON sender_identities
             WHEN NEW.is_default = 1
             BEGIN
                 SELECT RAISE(ABORT, 'simulated promote failure');
             END;",
        )
        .expect("install promote trigger");
    }
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::SetDefaultSenderIdentity {
            identity_id: ident_a2.clone(),
        },
        CoreError::Storage {
            op: "apply_account_preference_update",
            kind: StorageErrorKind::ConstraintViolation,
        },
    )
    .await;
    let after_failed_switch = store
        .load_account_summary(&acct_a)
        .await
        .expect("load after failed switch")
        .expect("acct_a");
    assert_eq!(after_failed_switch.sender_identities.len(), 2);
    assert_eq!(
        after_failed_switch.sender_identities[0].identity_id,
        ident_a1
    );
    assert!(after_failed_switch.sender_identities[0].is_default);

    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a1.clone(),
            promote_default_to: Some(ident_a2.clone()),
        },
        CoreError::Storage {
            op: "apply_account_preference_update",
            kind: StorageErrorKind::ConstraintViolation,
        },
    )
    .await;
    let after_failed_del = store
        .load_account_summary(&acct_a)
        .await
        .expect("load after failed promote delete")
        .expect("acct_a");
    assert_eq!(after_failed_del.sender_identities.len(), 2);
    assert_eq!(after_failed_del.sender_identities[0].identity_id, ident_a1);
    assert!(after_failed_del.sender_identities[0].is_default);
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db to drop trigger");
        conn.execute_batch("DROP TRIGGER fail_promote_default;")
            .expect("drop promote trigger");
    }

    // Switch default atomically to ident_a2.
    let switched = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::SetDefaultSenderIdentity {
                identity_id: ident_a2.clone(),
            },
        )
        .await
        .expect("switch default");
    assert_eq!(switched.sender_identities[0].identity_id, ident_a2);
    assert!(switched.sender_identities[0].is_default);
    assert_eq!(switched.sender_identities[1].identity_id, ident_a1);
    assert!(!switched.sender_identities[1].is_default);

    // Deleting default identity without promotion is rejected.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a2.clone(),
            promote_default_to: None,
        },
        CoreError::Validation("Cannot delete default sender identity"),
    )
    .await;

    // Self-promotion and cross-account promotion are rejected without mutating DB.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a2.clone(),
            promote_default_to: Some(ident_a2.clone()),
        },
        CoreError::Validation("Cannot promote deleted sender identity"),
    )
    .await;
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a2.clone(),
            promote_default_to: Some(ident_b1.clone()),
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;

    // Atomic delete-default + promote ident_a1 succeeds in one transaction.
    let promoted = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::DeleteSenderIdentity {
                identity_id: ident_a2,
                promote_default_to: Some(ident_a1.clone()),
            },
        )
        .await
        .expect("atomic promote and delete");
    assert_eq!(promoted.sender_identities.len(), 1);
    assert_eq!(promoted.sender_identities[0].identity_id, ident_a1);
    assert!(promoted.sender_identities[0].is_default);

    // Add third & fourth identities to test non-default DeleteSenderIdentity with promote_default_to.
    let with_third = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::AddSenderIdentity {
                display_name: String::from("Billing"),
                email_address: String::from("billing@custom.example"),
            },
        )
        .await
        .expect("add third");
    let ident_a3 = with_third.sender_identities[1].identity_id.clone();

    let with_fourth = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::AddSenderIdentity {
                display_name: String::from("Sales"),
                email_address: String::from("sales@custom.example"),
            },
        )
        .await
        .expect("add fourth");
    let ident_a4 = with_fourth
        .sender_identities
        .iter()
        .find(|id| id.email_address == "sales@custom.example")
        .expect("sales identity")
        .identity_id
        .clone();

    // Force identical created_at_ms on non-default siblings to verify deterministic identity_id ASC tie-breaking.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db for tie test");
        conn.execute(
            "UPDATE sender_identities SET created_at_ms = 5000 WHERE identity_id IN (?1, ?2)",
            rusqlite::params![ident_a3.as_str(), ident_a4.as_str()],
        )
        .expect("set tied created_at_ms");
    }
    let mut expected_siblings = [ident_a3.clone(), ident_a4.clone()];
    expected_siblings.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let expected_order = vec![
        ident_a1.clone(),
        expected_siblings[0].clone(),
        expected_siblings[1].clone(),
    ];
    let summary_tied = store
        .load_account_summary(&acct_a)
        .await
        .expect("load tied summary")
        .expect("acct_a summary");
    let summary_ids: Vec<_> = summary_tied
        .sender_identities
        .iter()
        .map(|id| id.identity_id.clone())
        .collect();
    assert_eq!(summary_ids, expected_order);
    let snap_tied = store.load_snapshot().await.expect("load tied snapshot");
    let snap_ids: Vec<_> = snap_tied
        .accounts
        .iter()
        .find(|a| a.account_id == acct_a)
        .expect("acct_a in snap")
        .sender_identities
        .iter()
        .map(|id| id.identity_id.clone())
        .collect();
    assert_eq!(snap_ids, expected_order);

    // Non-default delete rejects self-promotion and cross-account promotion.
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a3.clone(),
            promote_default_to: Some(ident_a3.clone()),
        },
        CoreError::Validation("Cannot promote deleted sender identity"),
    )
    .await;
    assert_pref_err(
        &store,
        &acct_a,
        AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id: ident_a3.clone(),
            promote_default_to: Some(ident_b1),
        },
        CoreError::Validation("Sender identity not found"),
    )
    .await;

    // Non-default delete with valid promote_default_to deletes target and promotes sibling atomically.
    let after_non_default_promote = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::DeleteSenderIdentity {
                identity_id: ident_a3,
                promote_default_to: Some(ident_a4.clone()),
            },
        )
        .await
        .expect("delete non-default with valid promotion");
    assert_eq!(after_non_default_promote.sender_identities.len(), 2);
    assert_eq!(
        after_non_default_promote.sender_identities[0].identity_id,
        ident_a4
    );
    assert!(after_non_default_promote.sender_identities[0].is_default);
    assert_eq!(
        after_non_default_promote.sender_identities[1].identity_id,
        ident_a1
    );
    assert!(!after_non_default_promote.sender_identities[1].is_default);

    // Direct non-default delete (promote_default_to: None) leaves current default intact.
    let after_del = store
        .apply_account_preference_update(
            &acct_a,
            AccountPreferenceUpdate::DeleteSenderIdentity {
                identity_id: ident_a1,
                promote_default_to: None,
            },
        )
        .await
        .expect("delete non-default");
    assert_eq!(after_del.sender_identities.len(), 1);
    assert_eq!(after_del.sender_identities[0].identity_id, ident_a4);
    assert!(after_del.sender_identities[0].is_default);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn inspect_account_removal_returns_zero_before_epic4_tables_and_counts_when_present() {
    let (root, paths) = temp_paths("inspect-removal");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");

    let acct_a = AccountId::new_v7();
    let acct_b = AccountId::new_v7();
    let acct_a_str = acct_a.as_str().to_owned();
    let acct_b_str = acct_b.as_str().to_owned();

    store
        .write_immediate("seed_two_accounts", move |conn| {
            insert_test_account(conn, &acct_a_str)?;
            insert_test_account(conn, &acct_b_str)?;
            conn.execute(
                "UPDATE accounts SET display_name = 'Alpha' WHERE account_id = ?1",
                rusqlite::params![acct_a_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed accounts");

    // Unknown account rejected cleanly with CoreError::Validation("Account not found").
    assert_eq!(
        store
            .inspect_account_removal(&AccountId::new_v7())
            .await
            .unwrap_err(),
        CoreError::Validation("Account not found")
    );

    // Empty v5+ `local_drafts` and an empty `outbox_items` still return exact 0 counts without mutation.
    let empty_inspection = store
        .inspect_account_removal(&acct_a)
        .await
        .expect("inspect empty account");
    assert_eq!(empty_inspection.account_id, acct_a);
    assert_eq!(empty_inspection.display_name, "Alpha");
    assert_eq!(empty_inspection.unsent_drafts_count, 0);
    assert_eq!(empty_inspection.pending_outbox_count, 0);

    // Real `local_drafts` rows for both accounts plus non-sent `outbox_items` rows.
    let acct_a_str = acct_a.as_str().to_owned();
    let acct_b_str = acct_b.as_str().to_owned();
    store
        .write_immediate("seed_draft_and_outbox_rows", move |conn| {
            conn.execute(
                "INSERT INTO local_drafts (
                    draft_id, account_id, draft_kind, subject, updated_at, updated_at_ms
                 ) VALUES
                    ('00000000-0000-7000-8000-000000000001', ?1, 'Composer', 'One', '2026-12-01T00:00:00Z', 1000),
                    ('00000000-0000-7000-8000-000000000002', ?1, 'Composer', 'Two', '2026-12-01T00:00:01Z', 1001),
                    ('00000000-0000-7000-8000-000000000003', ?2, 'Composer', 'Three', '2026-12-01T00:00:02Z', 1002)",
                rusqlite::params![acct_a_str, acct_b_str],
            )?;
            conn.execute(
                "INSERT INTO outbox_items (
                     outbox_id, account_id, from_display_name, from_email, rfc_message_id,
                     state, eml_blob_path, created_at, created_at_ms, updated_at, updated_at_ms
                 ) VALUES
                     ('o1', ?1, 'A', 'a@example.test', 'o1@example.test', 'pending', 'outbox_blobs/a/o1/sent.eml', '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000),
                     ('o2', ?1, 'A', 'a@example.test', 'o2@example.test', 'failed', 'outbox_blobs/a/o2/sent.eml', '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000),
                     ('o3', ?1, 'A', 'a@example.test', 'o3@example.test', 'uncertain', 'outbox_blobs/a/o3/sent.eml', '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000),
                     ('o4', ?1, 'A', 'a@example.test', 'o4@example.test', 'sent', 'outbox_blobs/a/o4/sent.eml', '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000),
                     ('o5', ?2, 'B', 'b@example.test', 'o5@example.test', 'pending', 'outbox_blobs/b/o5/sent.eml', '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000)",
                rusqlite::params![acct_a_str, acct_b_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed draft and outbox rows");

    let populated = store
        .inspect_account_removal(&acct_a)
        .await
        .expect("inspect populated");
    assert_eq!(populated.account_id, acct_a);
    assert_eq!(populated.display_name, "Alpha");
    assert_eq!(populated.unsent_drafts_count, 2);
    assert_eq!(populated.pending_outbox_count, 3);

    // Other account still has its own exact counts.
    let other = store
        .inspect_account_removal(&acct_b)
        .await
        .expect("inspect other");
    assert_eq!(other.unsent_drafts_count, 1);
    assert_eq!(other.pending_outbox_count, 1);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn delete_account_cascades_identities_and_reassigns_default_to_oldest_or_null() {
    let (root, paths) = temp_paths("delete-account");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");

    let acct_a = AccountId::new_v7();
    let acct_b = AccountId::new_v7();
    let acct_c = AccountId::new_v7();
    let acct_d = AccountId::new_v7();
    let ident_a = SenderIdentityId::new_v7();
    let ident_b = SenderIdentityId::new_v7();
    let ident_c = SenderIdentityId::new_v7();
    let ident_d = SenderIdentityId::new_v7();

    let acct_a_str = acct_a.as_str().to_owned();
    let acct_b_str = acct_b.as_str().to_owned();
    let acct_c_str = acct_c.as_str().to_owned();
    let acct_d_str = acct_d.as_str().to_owned();
    let ident_a_str = ident_a.as_str().to_owned();
    let ident_b_str = ident_b.as_str().to_owned();
    let ident_c_str = ident_c.as_str().to_owned();
    let ident_d_str = ident_d.as_str().to_owned();

    store
        .write_immediate("seed_multi_accounts", move |conn| {
            insert_test_account(conn, &acct_a_str)?;
            insert_test_account(conn, &acct_b_str)?;
            insert_test_account(conn, &acct_c_str)?;
            insert_test_account(conn, &acct_d_str)?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 1000, display_name = 'First' WHERE account_id = ?1",
                rusqlite::params![acct_a_str],
            )?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 2000, display_name = 'Second' WHERE account_id = ?1",
                rusqlite::params![acct_b_str],
            )?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 3000, display_name = 'Third' WHERE account_id = ?1",
                rusqlite::params![acct_c_str],
            )?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 4000, display_name = 'Fourth' WHERE account_id = ?1",
                rusqlite::params![acct_d_str],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'First', 'first@example.test', 1, '2026-12-01T00:00:00Z', 1000)",
                rusqlite::params![ident_a_str, acct_a_str],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Second', 'second@example.test', 1, '2026-12-01T00:00:00Z', 2000)",
                rusqlite::params![ident_b_str, acct_b_str],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Third', 'third@example.test', 1, '2026-12-01T00:00:00Z', 3000)",
                rusqlite::params![ident_c_str, acct_c_str],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Fourth', 'fourth@example.test', 1, '2026-12-01T00:00:00Z', 4000)",
                rusqlite::params![ident_d_str, acct_d_str],
            )?;
            // Set C (non-oldest) as default so non-default removal and oldest-promotion are both verified.
            conn.execute(
                "UPDATE app_settings SET default_account_id = ?1, updated_at_ms = 3000 WHERE id = 1",
                rusqlite::params![acct_c_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed accounts");

    // Deleting unknown account fails with Validation("Account not found").
    assert_eq!(
        store
            .delete_account(&AccountId::new_v7())
            .await
            .unwrap_err(),
        CoreError::Validation("Account not found")
    );

    // Deleting non-default account B preserves default_account_id = Some(C) and cascades B's identities.
    store
        .delete_account(&acct_b)
        .await
        .expect("delete non-default B");
    let snap_after_b = store.load_snapshot().await.expect("snap after B");
    assert_eq!(snap_after_b.accounts.len(), 3);
    assert_eq!(
        snap_after_b.settings.default_account_id,
        Some(acct_c.clone())
    );
    let remaining_b_idents: i64 = store
        .read_pool()
        .read("check_cascade_b", {
            let id = acct_b.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("count B identities");
    assert_eq!(remaining_b_idents, 0);

    // Deleting default account C when 2+ accounts remain (A oldest=1000, D newest=4000)
    // cascades C's identities and promotes oldest remaining account A.
    store
        .delete_account(&acct_c)
        .await
        .expect("delete default C");
    let snap_after_c = store.load_snapshot().await.expect("snap after C");
    assert_eq!(snap_after_c.accounts.len(), 2);
    assert_eq!(snap_after_c.accounts[0].account_id, acct_a);
    assert_eq!(snap_after_c.accounts[1].account_id, acct_d);
    assert_eq!(
        snap_after_c.settings.default_account_id,
        Some(acct_a.clone())
    );
    let remaining_c_idents: i64 = store
        .read_pool()
        .read("check_cascade_c", {
            let id = acct_c.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("count C identities");
    assert_eq!(remaining_c_idents, 0);

    // Deleting default account A promotes sole remaining account D.
    store
        .delete_account(&acct_a)
        .await
        .expect("delete default A");
    let snap_after_a = store.load_snapshot().await.expect("snap after A");
    assert_eq!(snap_after_a.accounts.len(), 1);
    assert_eq!(snap_after_a.accounts[0].account_id, acct_d);
    assert_eq!(snap_after_a.accounts[0].sender_identities.len(), 1);
    assert_eq!(
        snap_after_a.settings.default_account_id,
        Some(acct_d.clone())
    );

    // Removing last remaining account D sets default_account_id = NULL.
    store.delete_account(&acct_d).await.expect("delete last D");
    let snap_after_d = store.load_snapshot().await.expect("snap after D");
    assert!(snap_after_d.accounts.is_empty());
    assert_eq!(snap_after_d.settings.default_account_id, None);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn tied_created_at_ms_orders_snapshot_and_promotes_default_by_account_id_asc() {
    let (root, paths) = temp_paths("tied-created-at");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct_default = AccountId::parse("01900000-0000-7000-8000-000000000001").expect("uuid");
    let acct_larger = AccountId::parse("01900000-0000-7000-8000-000000000009").expect("uuid");
    let acct_smaller = AccountId::parse("01900000-0000-7000-8000-000000000002").expect("uuid");
    assert!(acct_larger.as_str() > acct_smaller.as_str());

    let default_str = acct_default.as_str().to_owned();
    let larger_str = acct_larger.as_str().to_owned();
    let smaller_str = acct_smaller.as_str().to_owned();

    // Insert the lexicographically larger account_id before the smaller one with identical created_at_ms
    // so SQLite rowid order opposes account_id ASC tie-breaking.
    store
        .write_immediate("seed_tied_accounts", move |conn| {
            insert_test_account(conn, &default_str)?;
            insert_test_account(conn, &larger_str)?;
            insert_test_account(conn, &smaller_str)?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 1000, display_name = 'Initial' WHERE account_id = ?1",
                rusqlite::params![default_str],
            )?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 2000, display_name = 'Larger' WHERE account_id = ?1",
                rusqlite::params![larger_str],
            )?;
            conn.execute(
                "UPDATE accounts SET created_at_ms = 2000, display_name = 'Smaller' WHERE account_id = ?1",
                rusqlite::params![smaller_str],
            )?;
            conn.execute(
                "UPDATE app_settings SET default_account_id = ?1, updated_at_ms = 2000 WHERE id = 1",
                rusqlite::params![default_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed tied accounts");

    let before = store
        .load_snapshot()
        .await
        .expect("load snapshot before delete");
    assert_eq!(before.accounts.len(), 3);
    assert_eq!(before.accounts[0].account_id, acct_default);
    assert_eq!(before.accounts[1].account_id, acct_smaller);
    assert_eq!(before.accounts[2].account_id, acct_larger);

    store
        .delete_account(&acct_default)
        .await
        .expect("delete initial default account");

    let after = store
        .load_snapshot()
        .await
        .expect("load snapshot after delete");
    assert_eq!(after.accounts.len(), 2);
    assert_eq!(after.accounts[0].account_id, acct_smaller);
    assert_eq!(after.accounts[1].account_id, acct_larger);
    assert_eq!(after.settings.default_account_id, Some(acct_smaller));

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
