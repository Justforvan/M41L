//! Tests for multi-account Mailbox Preferences, edit mode, sender identities, and snapshot pruning.

use std::sync::Arc;

use mail_core::credentials::{CredentialSlot, CredentialStore, SecretString};
use mail_core::domain::{AccountId, AppSettings, AppSnapshot, ProviderKind, TlsMode};
use mail_core::error::CoreError;
use mail_core::service::CoreEvent;

use super::{boot_controllable_test_core, drive_output, dummy_account};
use crate::app::preferences::AccountRowStatus;
use crate::app::sign_in::{SignInForm, SignInMode};
use crate::app::{ActiveSurface, AppState, Message, format_user_error};

/// Opens the retained v1 add form the way the pre-6-1 `+` handler did.
///
/// The user-facing add path is now Onboarding; these tests keep the v1 form and its
/// Preferences return path under regression.
fn open_v1_add_form(state: &mut AppState) {
    state.reset_sign_in(SignInForm::for_add_from_preferences());
    state.error_banner = None;
    state.surface = ActiveSurface::SignIn;
}

#[tokio::test]
async fn preferences_multi_account_add_test_edit_and_offline_identities_flow() {
    // format_user_error maps MissingCredentials to terse copy without internal UUIDs.
    assert_eq!(
        format_user_error(&CoreError::MissingCredentials {
            account_id: AccountId::new_v7()
        }),
        "Missing credentials"
    );
    assert_eq!(
        format_user_error(&CoreError::AuthRejected {
            host: String::from("imap.mail.me.com"),
            port: 993
        }),
        "Auth rejected: imap.mail.me.com:993"
    );

    let (root, _paths, creds, imap_stub, smtp_stub, core) =
        boot_controllable_test_core("prefs-flow", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    // 1) Initial zero-account onboarding adds first iCloud account.
    let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("app-pass-1")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "hello@m41domain.example",
    )));
    let _ = state.update(Message::ImapUsernameChanged(String::from("alice")));
    let add1_task = state.update(Message::ConnectSubmitted);
    let add1_done = drive_output(add1_task).await;
    let reload1 = state.update(add1_done);
    let snap1 = drive_output(reload1).await;
    let _ = state.update(snap1);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.snapshot.accounts.len(), 1);
    let acct1_id = state.snapshot.accounts[0].account_id.clone();

    // 2) The retained v1 add form stays put across a background SnapshotLoaded.
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    open_v1_add_form(&mut state);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: true
        }
    );
    let _ = state.update(Message::DisplayNameChanged(String::from("Draft Work")));
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(state.snapshot.clone()),
    ));
    assert_eq!(
        state.surface,
        ActiveSurface::SignIn,
        "background snapshot refresh must not bounce out of Add account form"
    );
    assert_eq!(state.sign_in.display_name, "Draft Work");

    // Cancel returns to Preferences and resets SignInForm.
    let _ = state.update(Message::CancelSignIn);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert!(state.sign_in.display_name.is_empty());

    // Add second account (Fastmail) from Preferences -> returns directly to Preferences with 2 accounts.
    open_v1_add_form(&mut state);
    let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
    let _ = state.update(Message::EmailChanged(String::from("work@fastmail.example")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("fast-pass")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Work")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "work@fastmail.example",
    )));
    let add2_task = state.update(Message::ConnectSubmitted);
    let add2_done = drive_output(add2_task).await;
    let reload2 = state.update(add2_done);
    assert_eq!(
        state.surface,
        ActiveSurface::Preferences,
        "adding from Preferences must return to Preferences"
    );
    let snap2 = drive_output(reload2).await;
    let _ = state.update(snap2);
    assert_eq!(state.snapshot.accounts.len(), 2);

    // 3) Test connection: busy dedupe, Connected, Auth rejected, Missing credentials.
    let test_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
    assert!(state.testing_accounts.contains_key(&acct1_id));
    assert_eq!(
        state
            .update(Message::TestAccountConnection(acct1_id.clone()))
            .units(),
        0
    );
    let test_done = drive_output(test_task).await;
    let _ = state.update(test_done);
    assert!(!state.testing_accounts.contains_key(&acct1_id));
    assert_eq!(
        state.account_statuses.get(&acct1_id),
        Some(&AccountRowStatus::Connected)
    );

    imap_stub.set(Err(CoreError::AuthRejected {
        host: String::from("imap.mail.me.com"),
        port: 993,
    }));
    let test_auth_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
    let test_auth_done = drive_output(test_auth_task).await;
    let _ = state.update(test_auth_done);
    assert_eq!(
        state.account_statuses.get(&acct1_id),
        Some(&AccountRowStatus::Error(String::from(
            "Auth rejected: imap.mail.me.com:993"
        )))
    );

    imap_stub.set(Ok(()));
    creds
        .delete(&acct1_id, CredentialSlot::SmtpPass)
        .expect("delete smtp_pass");
    let test_missing_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
    let test_missing_done = drive_output(test_missing_task).await;
    let _ = state.update(test_missing_done);
    assert_eq!(
        state.account_statuses.get(&acct1_id),
        Some(&AccountRowStatus::Error(String::from(
            "Missing credentials"
        )))
    );
    creds
        .set(
            &acct1_id,
            CredentialSlot::SmtpPass,
            &SecretString::new("app-pass-1"),
        )
        .expect("restore smtp_pass");

    // 4) Edit mode: prefilled fields, servers_expanded = true, blank password, SnapshotLoaded stays on Edit.
    let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Edit {
            account_id: acct1_id.clone()
        }
    );
    assert!(state.sign_in.servers_expanded);
    assert!(state.sign_in.password.expose_secret().is_empty());
    assert_eq!(state.sign_in.display_name, "Personal");
    assert_eq!(state.sign_in.imap_username, "alice");
    assert_eq!(state.sign_in.smtp_username, "alice@icloud.com");
    drop(state.view());

    // Auth failure in edit mode shows banner and preserves entered fields even across SnapshotLoaded(Ok).
    let _ = state.update(Message::DisplayNameChanged(String::from("Personal Edited")));
    smtp_stub.set(Err(CoreError::AuthRejected {
        host: String::from("smtp.mail.me.com"),
        port: 587,
    }));
    let fail_edit_task = state.update(Message::ConnectSubmitted);
    let fail_edit_done = drive_output(fail_edit_task).await;
    let _ = state.update(fail_edit_done);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: smtp.mail.me.com:587")
    );
    assert_eq!(state.sign_in.display_name, "Personal Edited");

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(state.snapshot.clone()),
    ));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: smtp.mail.me.com:587")
    );
    assert_eq!(state.sign_in.display_name, "Personal Edited");

    // Blank-password Save with missing keyring slot formats Rule 4 "Missing credentials" without UUID.
    smtp_stub.set(Ok(()));
    creds
        .delete(&acct1_id, CredentialSlot::SmtpPass)
        .expect("delete smtp_pass for edit error check");
    let missing_edit_task = state.update(Message::ConnectSubmitted);
    let missing_edit_done = drive_output(missing_edit_task).await;
    let _ = state.update(missing_edit_done);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(state.error_banner.as_deref(), Some("Missing credentials"));
    creds
        .set(
            &acct1_id,
            CredentialSlot::SmtpPass,
            &SecretString::new("app-pass-1"),
        )
        .expect("restore smtp_pass");

    // Blank-password Save succeeds, returns to Preferences, updates account, preserves sender_identities.
    let save_task = state.update(Message::ConnectSubmitted);
    let save_done = drive_output(save_task).await;
    let reload3 = state.update(save_done);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert!(!state.account_statuses.contains_key(&acct1_id));
    let snap3 = drive_output(reload3).await;
    let _ = state.update(snap3);
    let acct1 = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct1_id)
        .expect("acct1");
    assert_eq!(acct1.display_name, "Personal Edited");
    assert_eq!(acct1.sender_identities.len(), 1);
    assert_eq!(
        acct1.sender_identities[0].email_address,
        "hello@m41domain.example"
    );
    let orig_ident_id = acct1.sender_identities[0].identity_id.clone();

    // 5) Inline Identities disclosure works 100% offline with failing network stubs.
    imap_stub.set(Err(CoreError::ConnectionFailed {
        host: String::from("offline"),
        port: 993,
        reason: "offline",
    }));
    smtp_stub.set(Err(CoreError::ConnectionFailed {
        host: String::from("offline"),
        port: 587,
        reason: "offline",
    }));

    let _ = state.update(Message::ToggleIdentities(acct1_id.clone()));
    assert!(state.expanded_identities.contains(&acct1_id));

    // Invalid From email rejected locally keeping draft fields.
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct1_id.clone(),
        String::from("Support"),
    ));
    let _ = state.update(Message::IdentityDraftEmailChanged(
        acct1_id.clone(),
        String::from("invalid-email"),
    ));
    assert_eq!(
        state
            .update(Message::AddIdentitySubmitted(acct1_id.clone()))
            .units(),
        0
    );
    assert_eq!(
        state
            .identity_drafts
            .get(&acct1_id)
            .and_then(|d| d.error.as_deref()),
        Some("Invalid From email address")
    );

    // Valid custom-domain identity added offline and draft cleared.
    let _ = state.update(Message::IdentityDraftEmailChanged(
        acct1_id.clone(),
        String::from("support@m41domain.example"),
    ));
    let add_ident_task = state.update(Message::AddIdentitySubmitted(acct1_id.clone()));
    let add_ident_done = drive_output(add_ident_task).await;
    let reload4 = state.update(add_ident_done);
    let snap4 = drive_output(reload4).await;
    let _ = state.update(snap4);
    assert!(
        state
            .identity_drafts
            .get(&acct1_id)
            .expect("draft")
            .email_address
            .is_empty()
    );
    let acct1_with_two = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct1_id)
        .expect("acct1");
    assert_eq!(acct1_with_two.sender_identities.len(), 2);
    let support_ident_id = acct1_with_two.sender_identities[1].identity_id.clone();

    // Render Preferences view at both compact (640px) and desktop (1040px) widths.
    let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));
    drop(state.view());
    let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 720.0)));
    drop(state.view());

    // Populate unsaved draft inputs; SetDefaultIdentity and DeleteIdentity must preserve them.
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct1_id.clone(),
        String::from("Draft Keep"),
    ));
    let _ = state.update(Message::IdentityDraftEmailChanged(
        acct1_id.clone(),
        String::from("draft@m41domain.example"),
    ));

    // Switch default identity offline -> support becomes default while draft stays intact.
    let set_def_task = state.update(Message::SetDefaultIdentity(
        acct1_id.clone(),
        support_ident_id.clone(),
    ));
    let set_def_done = drive_output(set_def_task).await;
    let reload5 = state.update(set_def_done);
    let snap5 = drive_output(reload5).await;
    let _ = state.update(snap5);
    let draft_after_default = state.identity_drafts.get(&acct1_id).expect("draft");
    assert_eq!(draft_after_default.display_name, "Draft Keep");
    assert_eq!(draft_after_default.email_address, "draft@m41domain.example");
    let acct1_switched = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct1_id)
        .expect("acct1");
    assert_eq!(
        acct1_switched.sender_identities[0].identity_id,
        support_ident_id
    );
    assert!(acct1_switched.sender_identities[0].is_default);

    // Delete now-non-default original identity offline while draft still stays intact.
    let del_ident_task = state.update(Message::DeleteIdentity(acct1_id.clone(), orig_ident_id));
    let del_ident_done = drive_output(del_ident_task).await;
    let reload6 = state.update(del_ident_done);
    let snap6 = drive_output(reload6).await;
    let _ = state.update(snap6);
    let draft_after_del = state.identity_drafts.get(&acct1_id).expect("draft");
    assert_eq!(draft_after_del.display_name, "Draft Keep");
    assert_eq!(draft_after_del.email_address, "draft@m41domain.example");
    let acct1_final = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct1_id)
        .expect("acct1");
    assert_eq!(acct1_final.sender_identities.len(), 1);
    assert_eq!(
        acct1_final.sender_identities[0].identity_id,
        support_ident_id
    );
    assert!(acct1_final.sender_identities[0].is_default);

    // CoreEvent::AccountUpdated handled cleanly without panicking or bouncing surfaces.
    assert_eq!(
        state
            .update(Message::CoreControl(CoreEvent::AccountUpdated(acct1_id)))
            .units(),
        0
    );
    assert_eq!(state.surface, ActiveSurface::Preferences);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_test_invalidation_sign_in_generation_guards_and_empty_or_busy_open_guards() {
    let (root, _paths, _creds, _imap, _smtp, core) =
        boot_controllable_test_core("seq-guards", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    // 1) OpenAddAccount / OpenEditAccount blocked when zero accounts exist.
    assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert_eq!(
        state
            .update(Message::OpenEditAccount(AccountId::new_v7()))
            .units(),
        0
    );

    // 2) SnapshotLoaded(Ok) during initial onboarding resets SignInForm and invalidates prior generation.
    let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("typed-secret")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "hello@m41domain.example",
    )));
    let inflight_add_task = state.update(Message::ConnectSubmitted);
    assert!(state.sign_in.connecting);
    let stale_add_seq = state.sign_in_seq;
    let inflight_add_msg = drive_output(inflight_add_task).await;

    // Background SnapshotLoaded(Ok) arrives with the committed account before AddAccountCompleted lands.
    let db_snap = core.snapshot().await.expect("db snap");
    let acct_id = db_snap.accounts[0].account_id.clone();
    let _ = state.update(Message::SnapshotLoaded(state.snapshot_seq, Ok(db_snap)));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(!state.sign_in.connecting);
    assert!(state.sign_in.password.expose_secret().is_empty());
    assert!(state.sign_in.email.is_empty());
    assert_ne!(state.sign_in_seq, stale_add_seq);

    // Stale AddAccountCompleted (both Ok and Err) from prior generation must be ignored.
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.update(inflight_add_msg).units(), 0);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert_eq!(
        state
            .update(Message::AddAccountCompleted(
                stale_add_seq,
                Err(String::from("stale-add-err")),
            ))
            .units(),
        0
    );
    assert!(state.error_banner.is_none());

    // 3) In-flight TestAccountConnection is invalidated when UpdateAccountCompleted(Ok) saves the account.
    let inflight_test_task = state.update(Message::TestAccountConnection(acct_id.clone()));
    assert!(state.testing_accounts.contains_key(&acct_id));
    let inflight_test_msg = drive_output(inflight_test_task).await;
    let stale_test_seq = match &inflight_test_msg {
        Message::TestAccountConnectionCompleted(_, seq, _) => *seq,
        other => panic!("unexpected msg {other:?}"),
    };

    // Open Edit and Save while the earlier TestAccountConnection is still in flight.
    let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
    let _ = state.update(Message::DisplayNameChanged(String::from("Updated")));
    let edit_task = state.update(Message::ConnectSubmitted);
    assert!(state.sign_in.connecting);

    // OpenAddAccount / OpenEditAccount blocked while sign_in.connecting is true.
    let busy_seq = state.sign_in_seq;
    assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
    assert_eq!(
        state
            .update(Message::OpenEditAccount(acct_id.clone()))
            .units(),
        0
    );
    assert_eq!(state.sign_in_seq, busy_seq);

    let edit_done = drive_output(edit_task).await;
    let reload_after_edit = state.update(edit_done);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert!(
        !state.testing_accounts.contains_key(&acct_id),
        "UpdateAccountCompleted(Ok) must clear active Testing... state"
    );
    assert!(!state.account_statuses.contains_key(&acct_id));
    let snap_after_edit = drive_output(reload_after_edit).await;
    let _ = state.update(snap_after_edit);

    // Pre-edit TestAccountConnectionCompleted (Ok or Err) must be ignored as stale.
    assert_eq!(state.update(inflight_test_msg).units(), 0);
    assert!(!state.account_statuses.contains_key(&acct_id));
    assert_eq!(
        state
            .update(Message::TestAccountConnectionCompleted(
                acct_id.clone(),
                stale_test_seq,
                Err(String::from("Auth rejected: stale")),
            ))
            .units(),
        0
    );
    assert!(!state.account_statuses.contains_key(&acct_id));

    // 4) Stale UpdateAccountCompleted (both Ok and Err) ignored after form reset.
    let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
    let old_edit_seq = state.sign_in_seq;
    let _ = state.update(Message::CancelSignIn);
    open_v1_add_form(&mut state);
    let active_add_seq = state.sign_in_seq;
    let count_before = state.snapshot.accounts.len();
    assert_eq!(
        state
            .update(Message::UpdateAccountCompleted(
                old_edit_seq,
                Ok(dummy_account()),
            ))
            .units(),
        0
    );
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(state.sign_in_seq, active_add_seq);
    assert_eq!(state.snapshot.accounts.len(), count_before);
    let _ = state.update(Message::CancelSignIn);
    assert_eq!(
        state
            .update(Message::UpdateAccountCompleted(
                old_edit_seq,
                Err(String::from("stale-edit-err")),
            ))
            .units(),
        0
    );
    assert!(state.error_banner.is_none());

    // 5) AccountPreferenceUpdated(Err) for a deleted/absent account must NOT recreate identity_drafts entry.
    let ghost_id = AccountId::new_v7();
    assert_eq!(
        state
            .update(Message::AccountPreferenceUpdated(
                ghost_id.clone(),
                false,
                Err(String::from("Account not found")),
            ))
            .units(),
        0
    );
    assert!(!state.identity_drafts.contains_key(&ghost_id));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn edit_mode_password_server_wiring_identity_error_recovery_and_snapshot_pruning() {
    let (root, _paths, creds, _imap, _smtp, core) =
        boot_controllable_test_core("edit-prune", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    // Seed two accounts: iCloud (distinct imap_username) and Fastmail.
    let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new(
        "old-icloud-pass",
    )));
    let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "hello@m41domain.example",
    )));
    let _ = state.update(Message::ImapUsernameChanged(String::from("alice-imap")));
    let t1 = state.update(Message::ConnectSubmitted);
    let m1 = drive_output(t1).await;
    let r1 = state.update(m1);
    let s1 = drive_output(r1).await;
    let _ = state.update(s1);
    let acct1_id = state.snapshot.accounts[0].account_id.clone();

    let _ = state.update(Message::OpenPreferences);
    open_v1_add_form(&mut state);
    let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
    let _ = state.update(Message::EmailChanged(String::from("work@fastmail.fm")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("fast-pass")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Work")));
    let _ = state.update(Message::FromEmailChanged(String::from("work@fastmail.fm")));
    let t2 = state.update(Message::ConnectSubmitted);
    let m2 = drive_output(t2).await;
    let r2 = state.update(m2);
    let s2 = drive_output(r2).await;
    let _ = state.update(s2);
    let acct2_id = state.snapshot.accounts[1].account_id.clone();

    // 1) Edit mode: EmailChanged preserves custom imap_username; invalid port rejected keeping fields;
    //    provider/server edits + PasswordChanged persist to snapshot and update keyring.
    let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
    let _ = state.update(Message::EmailChanged(String::from("alice2@icloud.com")));
    assert_eq!(state.sign_in.imap_username, "alice-imap");
    assert_eq!(state.sign_in.smtp_username, "alice2@icloud.com");

    let _ = state.update(Message::ImapPortChanged(String::from("0")));
    assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);
    assert_eq!(state.error_banner.as_deref(), Some("Invalid IMAP port"));
    assert_eq!(state.sign_in.smtp_username, "alice2@icloud.com");

    let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
    let _ = state.update(Message::DisplayNameChanged(String::from("SelfHost")));
    let _ = state.update(Message::ImapHostChanged(String::from(
        "imap.selfhost.example",
    )));
    let _ = state.update(Message::ImapPortChanged(String::from("1993")));
    let _ = state.update(Message::ImapTlsModeSelected(TlsMode::RequiredStartTls));
    let _ = state.update(Message::SmtpHostChanged(String::from(
        "smtp.selfhost.example",
    )));
    let _ = state.update(Message::SmtpPortChanged(String::from("2465")));
    let _ = state.update(Message::SmtpTlsModeSelected(TlsMode::ImplicitTls));
    let _ = state.update(Message::SmtpUsernameChanged(String::from("smtp-selfhost")));
    let _ = state.update(Message::PasswordChanged(SecretString::new(
        "replaced-secret-pw",
    )));

    let save_task = state.update(Message::ConnectSubmitted);
    let save_msg = drive_output(save_task).await;
    let reload_save = state.update(save_msg);
    let snap_save = drive_output(reload_save).await;
    let _ = state.update(snap_save);

    let edited = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct1_id)
        .expect("edited acct1");
    assert_eq!(edited.display_name, "SelfHost");
    assert_eq!(edited.provider_kind, ProviderKind::Custom);
    assert_eq!(edited.imap_host, "imap.selfhost.example");
    assert_eq!(edited.imap_port, 1993);
    assert_eq!(edited.imap_tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(edited.imap_username, "alice-imap");
    assert_eq!(edited.smtp_host, "smtp.selfhost.example");
    assert_eq!(edited.smtp_port, 2465);
    assert_eq!(edited.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(edited.smtp_username, "smtp-selfhost");
    let sole_ident = edited.sender_identities[0].identity_id.clone();
    assert_eq!(
        creds
            .get(&acct1_id, CredentialSlot::ImapPass)
            .expect("imap updated")
            .expose_secret(),
        "replaced-secret-pw"
    );
    assert_eq!(
        creds
            .get(&acct1_id, CredentialSlot::SmtpPass)
            .expect("smtp updated")
            .expose_secret(),
        "replaced-secret-pw"
    );

    // 1b) Non-iCloud Edit prefill (Fastmail) preserves server fields and mirrors EmailChanged.
    let _ = state.update(Message::OpenEditAccount(acct2_id.clone()));
    assert_eq!(state.sign_in.provider, ProviderKind::Fastmail);
    assert_eq!(state.sign_in.imap_host, "imap.fastmail.com");
    assert_eq!(state.sign_in.imap_port, "993");
    assert_eq!(state.sign_in.imap_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(state.sign_in.smtp_host, "smtp.fastmail.com");
    assert_eq!(state.sign_in.smtp_port, "465");
    assert_eq!(state.sign_in.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(state.sign_in.imap_username, "work@fastmail.fm");
    assert_eq!(state.sign_in.smtp_username, "work@fastmail.fm");
    let _ = state.update(Message::EmailChanged(String::from("work2@fastmail.fm")));
    assert_eq!(state.sign_in.imap_username, "work2@fastmail.fm");
    assert_eq!(state.sign_in.smtp_username, "work2@fastmail.fm");
    let save_fast_task = state.update(Message::ConnectSubmitted);
    let save_fast_msg = drive_output(save_fast_task).await;
    let reload_fast = state.update(save_fast_msg);
    let snap_fast = drive_output(reload_fast).await;
    let _ = state.update(snap_fast);
    let fast_edited = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct2_id)
        .expect("edited acct2");
    assert_eq!(fast_edited.provider_kind, ProviderKind::Fastmail);
    assert_eq!(fast_edited.imap_host, "imap.fastmail.com");
    assert_eq!(fast_edited.imap_port, 993);
    assert_eq!(fast_edited.imap_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(fast_edited.smtp_host, "smtp.fastmail.com");
    assert_eq!(fast_edited.smtp_port, 465);
    assert_eq!(fast_edited.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(fast_edited.imap_username, "work2@fastmail.fm");
    assert_eq!(fast_edited.smtp_username, "work2@fastmail.fm");

    // 2) draft.busy dedupe and AccountPreferenceUpdated(_, _, Err(_)) recovery.
    let _ = state.update(Message::ToggleIdentities(acct1_id.clone()));
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct1_id.clone(),
        String::from("Sales"),
    ));
    let _ = state.update(Message::IdentityDraftEmailChanged(
        acct1_id.clone(),
        String::from("sales@m41domain.example"),
    ));
    let bad_del_task = state.update(Message::DeleteIdentity(
        acct1_id.clone(),
        sole_ident.clone(),
    ));
    assert!(state.identity_drafts.get(&acct1_id).expect("draft").busy);

    // While draft.busy is true, duplicate mutations and input edits are ignored.
    assert_eq!(
        state
            .update(Message::AddIdentitySubmitted(acct1_id.clone()))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::SetDefaultIdentity(
                acct1_id.clone(),
                sole_ident.clone(),
            ))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::DeleteIdentity(acct1_id.clone(), sole_ident))
            .units(),
        0
    );
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct1_id.clone(),
        String::from("IgnoredWhileBusy"),
    ));
    assert_eq!(
        state
            .identity_drafts
            .get(&acct1_id)
            .expect("draft")
            .display_name,
        "Sales"
    );

    let bad_del_msg = drive_output(bad_del_task).await;
    let _ = state.update(bad_del_msg);
    let recovered_draft = state.identity_drafts.get(&acct1_id).expect("draft");
    assert!(!recovered_draft.busy);
    assert_eq!(
        recovered_draft.error.as_deref(),
        Some("Cannot delete sole sender identity")
    );
    assert_eq!(recovered_draft.display_name, "Sales");
    assert_eq!(recovered_draft.email_address, "sales@m41domain.example");

    // 3) Synthetic SnapshotLoaded(Ok) removing acct1 while editing acct1 -> editing_missing
    //    resets SignInForm, clears banner, returns to Preferences, and prunes all per-account maps.
    let _ = state.update(Message::TestAccountConnection(acct1_id.clone()));
    state
        .account_statuses
        .insert(acct1_id.clone(), AccountRowStatus::Connected);
    state
        .account_statuses
        .insert(acct2_id.clone(), AccountRowStatus::Connected);
    let _ = state.update(Message::ToggleIdentities(acct2_id.clone()));
    let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
    state.error_banner = Some(String::from("Old edit error"));

    let acct2_summary = state
        .snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == acct2_id)
        .expect("acct2")
        .clone();
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: Some(acct2_id.clone()),
                updated_at_ms: 100,
            },
            accounts: vec![acct2_summary],
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert!(state.sign_in.display_name.is_empty());
    assert!(state.error_banner.is_none());
    assert!(!state.testing_accounts.contains_key(&acct1_id));
    assert!(!state.test_seq.contains_key(&acct1_id));
    assert!(!state.account_statuses.contains_key(&acct1_id));
    assert!(!state.expanded_identities.contains(&acct1_id));
    assert!(!state.identity_drafts.contains_key(&acct1_id));
    assert!(state.account_statuses.contains_key(&acct2_id));
    assert!(state.expanded_identities.contains(&acct2_id));

    // 4) Synthetic SnapshotLoaded(Ok) removing the last remaining account resets SignInForm,
    //    clears banner, switches to SignIn, and empties all per-account maps.
    let _ = state.update(Message::TestAccountConnection(acct2_id.clone()));
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct2_id.clone(),
        String::from("Keep"),
    ));
    let _ = state.update(Message::OpenEditAccount(acct2_id.clone()));
    state.error_banner = Some(String::from("Edit error before wipe"));
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 101,
            },
            accounts: Vec::new(),
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert!(state.onboarding.as_ref().is_some_and(|session| {
        session.mode == crate::app::onboarding::SessionMode::FirstRun
            && session.step == crate::app::onboarding::Step::Welcome
    }));
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert!(state.sign_in.display_name.is_empty());
    assert!(state.error_banner.is_none());
    assert!(state.testing_accounts.is_empty());
    assert!(state.test_seq.is_empty());
    assert!(state.account_statuses.is_empty());
    assert!(state.expanded_identities.is_empty());
    assert!(state.identity_drafts.is_empty());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn preferences_folder_mapping_sync_interval_and_manual_sync_transitions() {
    use mail_core::credentials::SecretString;
    use mail_core::domain::{
        AddAccountRequest, ProviderKind, StandardFolder, SyncInterval, TlsMode,
    };

    use super::{boot_test_core, drive_output};

    let make_req = |name: &str, email: &str| AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from(name),
        from_email: String::from(email),
        imap_host: String::from("imap.example.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from(email),
        imap_password: SecretString::new("secret-imap"),
        smtp_host: String::from("smtp.example.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from(email),
        smtp_password: SecretString::new("secret-smtp"),
    };

    let (root, _paths, _creds, core) = boot_test_core("prefs-sync-folders", Ok(()), Ok(())).await;
    let acct1 = core
        .add_account(make_req("Alpha", "alpha@m41domain.example"))
        .await
        .expect("add acct1");
    let acct2 = core
        .add_account(make_req("Beta", "beta@m41domain.example"))
        .await
        .expect("add acct2");
    let snap = core.snapshot().await.expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let _ = state.update(Message::OpenPreferences);

    // 1. SetFolderMapping (Ok) persists and clears folder_mapping_error.
    let map_task = state.update(Message::SetFolderMapping(
        acct1.account_id.clone(),
        StandardFolder::Archive,
        String::from("MyArchive"),
    ));
    let map_msg = drive_output(map_task).await;
    let reload_task = state.update(map_msg);
    let reload_msg = drive_output(reload_task).await;
    let _ = state.update(reload_msg);
    assert!(state.folder_mapping_error.is_none());
    assert!(
        state.snapshot.accounts[0]
            .folder_mappings
            .iter()
            .any(|m| m.standard_folder == StandardFolder::Archive
                && m.remote_folder_name == "MyArchive")
    );

    // 2. Colliding SetFolderMapping surfaces folder_mapping_error for the selected account.
    let col_task = state.update(Message::SetFolderMapping(
        acct1.account_id.clone(),
        StandardFolder::Sent,
        String::from("MyArchive"),
    ));
    let col_msg = drive_output(col_task).await;
    let _ = state.update(col_msg);
    assert_eq!(
        state.folder_mapping_error.as_deref(),
        Some("Folder already mapped")
    );

    // 3. Stale FolderMappingUpdated error for acct1 after switching to acct2 is ignored.
    let _ = state.update(Message::SelectFoldersAccount(acct2.account_id.clone()));
    assert!(state.folder_mapping_error.is_none());
    let _ = state.update(Message::FolderMappingUpdated(
        acct1.account_id.clone(),
        Err(String::from("Stale collision")),
    ));
    assert!(
        state.folder_mapping_error.is_none(),
        "stale error for non-selected account must not pollute selected account"
    );

    // 4. SetSyncInterval updates account sync_interval cleanly.
    let sync_task = state.update(Message::SetSyncInterval(
        acct1.account_id.clone(),
        SyncInterval::Manual,
    ));
    let sync_msg = drive_output(sync_task).await;
    let reload_task = state.update(sync_msg);
    let reload_msg = drive_output(reload_task).await;
    let _ = state.update(reload_msg);
    assert_eq!(
        state.snapshot.accounts[0].sync_interval,
        SyncInterval::Manual
    );

    // 5. ManualSyncRequested -> ManualSyncCompleted (Ok & Err).
    let manual_task = state.update(Message::ManualSyncRequested);
    let manual_msg = drive_output(manual_task).await;
    let _ = state.update(manual_msg);
    assert!(state.error_banner.is_none());
    let _ = state.update(Message::ManualSyncCompleted(Err(String::from(
        "Sync failed",
    ))));
    assert_eq!(state.error_banner.as_deref(), Some("Sync failed"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
