//! Tests for 2->1 and 1->0 account removal UI transitions and Add Account preservation.

use std::sync::Arc;

use mail_core::credentials::{CredentialSlot, CredentialStore, SecretString};
use mail_core::domain::{
    AccountRemovalInspection, AddAccountRequest, AppSettings, AppSnapshot, ProviderKind, TlsMode,
};
use mail_core::service::CoreEvent;

use super::{boot_test_core, drive_output, dummy_account};
use crate::app::modal::{ConfirmationModal, FocusTarget, ModalFocus};
use crate::app::preferences::AccountRowStatus;
use crate::app::sign_in::SignInMode;
use crate::app::{ActiveSurface, AppState, Message};

#[tokio::test]
async fn ui_account_removal_transitions_two_to_one_and_one_to_zero_and_handles_modal_error() {
    let (root, _paths, creds, core) = boot_test_core("ui-remove-flow", Ok(()), Ok(())).await;
    let acct_a = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("Alpha"),
            from_email: String::from("alpha@m41domain.example"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alpha"),
            imap_password: SecretString::new("alpha-pass"),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alpha@icloud.com"),
            smtp_password: SecretString::new("alpha-pass"),
        })
        .await
        .expect("seed A");
    let acct_b = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Beta"),
            from_email: String::from("beta@custom.example"),
            imap_host: String::from("imap.custom.example"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("beta"),
            imap_password: SecretString::new("beta-pass"),
            smtp_host: String::from("smtp.custom.example"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("beta"),
            smtp_password: SecretString::new("beta-pass"),
        })
        .await
        .expect("seed B");

    let snapshot = core.snapshot().await.expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let _ = state.update(Message::OpenPreferences);

    // Seed per-account UI maps for both accounts so pruning is verified.
    state
        .account_statuses
        .insert(acct_a.account_id.clone(), AccountRowStatus::Connected);
    state
        .account_statuses
        .insert(acct_b.account_id.clone(), AccountRowStatus::Connected);
    state.expanded_identities.insert(acct_a.account_id.clone());
    state.expanded_identities.insert(acct_b.account_id.clone());
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct_a.account_id.clone(),
        String::from("AlphaAlias"),
    ));
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct_b.account_id.clone(),
        String::from("BetaAlias"),
    ));

    // Open modal for account A.
    let insp_a_task = state.update(Message::RequestRemoveAccount(acct_a.account_id.clone()));
    let insp_a_msg = drive_output(insp_a_task).await;
    let _ = state.update(insp_a_msg);
    assert!(state.modal.is_some());

    // Error inside modal clears busy and displays inline danger feedback without losing accounts.
    state.modal.as_mut().expect("modal").busy = true;
    let _ = state.update(Message::RemoveAccountCompleted(
        acct_a.account_id.clone(),
        Err(String::from(
            "storage error during delete_account: sqlite_busy",
        )),
    ));
    let errored_modal = state.modal.as_ref().expect("modal remains open on error");
    assert!(!errored_modal.busy);
    assert_eq!(
        errored_modal.error.as_deref(),
        Some("storage error during delete_account: sqlite_busy")
    );
    assert_eq!(state.snapshot.accounts.len(), 2);
    drop(state.view());

    // Confirm removal of A (2 -> 1): stays on Preferences, prunes A maps, keeps B intact.
    let _ = state.update(Message::ModalFocusToggled);
    assert_eq!(
        state.modal.as_ref().expect("modal").focused,
        ModalFocus::Confirm
    );
    let rm_a_task = state.update(Message::ModalActivateFocused);
    assert!(state.modal.as_ref().expect("modal").busy);
    let rm_a_msg = drive_output(rm_a_task).await;
    let seq_before_a = state.snapshot_seq;
    let stale_snap_before_a = state.snapshot.clone();
    let reload_after_a = state.update(rm_a_msg);
    assert!(
        state.snapshot_seq > seq_before_a,
        "RemoveAccountCompleted(Ok) must advance snapshot_seq"
    );
    assert_eq!(reload_after_a.units(), 1);
    let _ = state.update(Message::SnapshotLoaded(
        seq_before_a,
        Ok(stale_snap_before_a),
    ));
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert!(state.modal.is_none());
    assert_eq!(state.snapshot.accounts.len(), 1);
    assert_eq!(state.snapshot.accounts[0].account_id, acct_b.account_id);
    assert_eq!(
        state.snapshot.settings.default_account_id,
        Some(acct_b.account_id.clone())
    );
    assert!(!state.account_statuses.contains_key(&acct_a.account_id));
    assert!(!state.expanded_identities.contains(&acct_a.account_id));
    assert!(!state.identity_drafts.contains_key(&acct_a.account_id));
    assert!(state.account_statuses.contains_key(&acct_b.account_id));
    assert!(state.expanded_identities.contains(&acct_b.account_id));
    assert!(
        creds
            .get(&acct_a.account_id, CredentialSlot::ImapPass)
            .is_err()
    );
    let reload_a_msg = drive_output(reload_after_a).await;
    let _ = state.update(reload_a_msg);
    assert_eq!(state.snapshot.accounts.len(), 1);
    assert_eq!(state.snapshot.accounts[0].account_id, acct_b.account_id);
    drop(state.view());

    // Confirm removal of last remaining account B (1 -> 0): transitions straight to SignIn.
    let insp_b_task = state.update(Message::RequestRemoveAccount(acct_b.account_id.clone()));
    let insp_b_msg = drive_output(insp_b_task).await;
    let _ = state.update(insp_b_msg);
    let rm_b_task = state.update(Message::ModalConfirmed);
    let rm_b_msg = drive_output(rm_b_task).await;
    let seq_before_b = state.snapshot_seq;
    let stale_snap_before_b = state.snapshot.clone();
    let reload_after_b = state.update(rm_b_msg);
    assert!(
        state.snapshot_seq > seq_before_b,
        "1->0 RemoveAccountCompleted(Ok) must advance snapshot_seq"
    );
    assert_eq!(reload_after_b.units(), 1);
    let _ = state.update(Message::SnapshotLoaded(
        seq_before_b,
        Ok(stale_snap_before_b),
    ));
    let reload_b_msg = drive_output(reload_after_b).await;
    let _ = state.update(reload_b_msg);

    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.modal.is_none());
    assert!(state.restored_focus.is_none());
    assert!(state.inspecting_removal.is_none());
    assert!(state.snapshot.accounts.is_empty());
    assert_eq!(state.snapshot.settings.default_account_id, None);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert!(state.sign_in.display_name.is_empty());
    assert!(state.account_statuses.is_empty());
    assert!(state.expanded_identities.is_empty());
    assert!(state.identity_drafts.is_empty());
    assert!(creds.is_empty());
    drop(state.view());

    // A second CoreEvent::AccountRemoved after already transitioning to empty SignIn must NOT
    // wipe typed credentials, error_banner, or sign_in_seq.
    let _ = state.update(Message::EmailChanged(String::from("fresh@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("typed-secret")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Fresh")));
    state.error_banner = Some(String::from("Keep this error"));
    let seq_before_dup = state.sign_in_seq;
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(
        acct_b.account_id.clone(),
    )));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(state.sign_in.email, "fresh@icloud.com");
    assert_eq!(state.sign_in.password.expose_secret(), "typed-secret");
    assert_eq!(state.sign_in.display_name, "Fresh");
    assert_eq!(state.error_banner.as_deref(), Some("Keep this error"));
    assert_eq!(state.sign_in_seq, seq_before_dup);

    // CoreEvent::AccountRemoved during SignInMode::Edit (2 -> 1) resets SignInForm and returns to Preferences.
    let acct_x = dummy_account();
    let acct_y = dummy_account();
    let acct_x_id = acct_x.account_id.clone();
    let acct_y_id = acct_y.account_id.clone();
    state.snapshot.accounts = vec![acct_x.clone(), acct_y.clone()];
    state.snapshot.settings.default_account_id = Some(acct_x_id.clone());
    state.surface = ActiveSurface::Preferences;
    let _ = state.update(Message::OpenEditAccount(acct_x_id.clone()));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    state.error_banner = Some(String::from("Edit error"));
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(
        acct_x_id.clone(),
    )));
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert!(state.error_banner.is_none());
    assert_eq!(state.snapshot.accounts.len(), 1);
    assert_eq!(state.snapshot.accounts[0].account_id, acct_y_id);

    // SnapshotLoaded pruning of modal, inspecting_removal, and restored_focus (2 -> 1 and 1 -> 0).
    let acct_z = dummy_account();
    let acct_z_id = acct_z.account_id.clone();
    state.snapshot.accounts = vec![acct_y.clone(), acct_z.clone()];
    state.surface = ActiveSurface::Preferences;

    // Vanished target (acct_z) cleared across 2 -> 1 SnapshotLoaded.
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: acct_z_id.clone(),
            display_name: String::from("Z"),
            unsent_drafts_count: 1,
            pending_outbox_count: 0,
        },
    ));
    state.inspecting_removal = Some((acct_z_id.clone(), 9));
    state.restored_focus = Some(FocusTarget::RemoveAccountButton(acct_z_id.clone()));
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: Some(acct_y_id.clone()),
                updated_at_ms: 200,
            },
            accounts: vec![acct_y.clone()],
            outbox_items: Vec::new(),
        }),
    ));
    assert!(state.modal.is_none());
    assert!(state.inspecting_removal.is_none());
    assert!(state.restored_focus.is_none());

    // Surviving sibling target (acct_y) preserved across 2 -> 1 SnapshotLoaded, then cleared on 1 -> 0.
    state.snapshot.accounts = vec![acct_y.clone(), acct_z.clone()];
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: acct_y_id.clone(),
            display_name: String::from("Y"),
            unsent_drafts_count: 0,
            pending_outbox_count: 1,
        },
    ));
    state.inspecting_removal = Some((acct_y_id.clone(), 10));
    state.restored_focus = Some(FocusTarget::RemoveAccountButton(acct_y_id.clone()));
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: Some(acct_y_id.clone()),
                updated_at_ms: 201,
            },
            accounts: vec![acct_y.clone()],
            outbox_items: Vec::new(),
        }),
    ));
    assert!(
        state
            .modal
            .as_ref()
            .is_some_and(|m| m.targets_account(&acct_y_id))
    );
    assert_eq!(state.inspecting_removal, Some((acct_y_id.clone(), 10)));
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::RemoveAccountButton(acct_y_id.clone()))
    );

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 202,
            },
            accounts: Vec::new(),
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.modal.is_none());
    assert!(state.inspecting_removal.is_none());
    assert!(state.restored_focus.is_none());

    // CoreEvent::AccountRemoved delivered independently also prunes and switches 1 -> 0 straight to SignIn.
    let acct_c = dummy_account();
    let acct_c_id = acct_c.account_id.clone();
    state.snapshot.accounts.push(acct_c);
    state.snapshot.settings.default_account_id = Some(acct_c_id.clone());
    state.surface = ActiveSurface::Preferences;
    state
        .account_statuses
        .insert(acct_c_id.clone(), AccountRowStatus::Connected);
    state.expanded_identities.insert(acct_c_id.clone());
    let seq_before_c = state.snapshot_seq;
    let stale_snap_before_c = state.snapshot.clone();
    let reload_after_c = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct_c_id)));
    assert!(
        state.snapshot_seq > seq_before_c,
        "CoreEvent::AccountRemoved must advance snapshot_seq"
    );
    assert_eq!(reload_after_c.units(), 1);
    let _ = state.update(Message::SnapshotLoaded(
        seq_before_c,
        Ok(stale_snap_before_c),
    ));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.snapshot.accounts.is_empty());
    assert!(state.account_statuses.is_empty());
    assert!(state.expanded_identities.is_empty());
    let reload_c_msg = drive_output(reload_after_c).await;
    let _ = state.update(reload_c_msg);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.snapshot.accounts.is_empty());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn one_to_zero_removal_during_add_account_preserves_in_progress_form() {
    let (root, _paths, _creds, core) = boot_test_core("remove-during-add", Ok(()), Ok(())).await;
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    let initial_snap = AppSnapshot {
        settings: AppSettings {
            global_notifications_enabled: true,
            default_account_id: Some(acct_id.clone()),
            updated_at_ms: 1,
        },
        accounts: vec![acct.clone()],
        outbox_items: Vec::new(),
    };
    let (mut state, _) = AppState::new(Arc::clone(&core), initial_snap);

    // 1) CoreEvent::AccountRemoved (1 -> 0) during SignInMode::Add { return_to_preferences: true }
    //    flips return_to_preferences to false without wiping typed fields, error_banner, or sign_in_seq.
    let _ = state.update(Message::OpenPreferences);
    let _ = state.update(Message::OpenAddAccount);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: true
        }
    );
    let _ = state.update(Message::EmailChanged(String::from("new@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("draft-secret")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Work Draft")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "work@m41domain.example",
    )));
    state.error_banner = Some(String::from("Auth rejected: imap.mail.me.com:993"));
    let seq_before_event = state.sign_in_seq;

    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct_id)));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.snapshot.accounts.is_empty());
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert_eq!(state.sign_in.email, "new@icloud.com");
    assert_eq!(state.sign_in.password.expose_secret(), "draft-secret");
    assert_eq!(state.sign_in.display_name, "Work Draft");
    assert_eq!(state.sign_in.from_email, "work@m41domain.example");
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: imap.mail.me.com:993")
    );
    assert_eq!(state.sign_in_seq, seq_before_event);

    // 2) Empty SnapshotLoaded(Ok) arriving directly during SignInMode::Add { return_to_preferences: true }
    //    also transitions return_to_preferences to false while preserving fields, auth banner, and sign_in_seq.
    state.snapshot.accounts.push(acct);
    state.sign_in.mode = SignInMode::Add {
        return_to_preferences: true,
    };
    let seq_before_snap = state.sign_in_seq;
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 2,
            },
            accounts: Vec::new(),
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.snapshot.accounts.is_empty());
    assert_eq!(
        state.sign_in.mode,
        SignInMode::Add {
            return_to_preferences: false
        }
    );
    assert_eq!(state.sign_in.email, "new@icloud.com");
    assert_eq!(state.sign_in.password.expose_secret(), "draft-secret");
    assert_eq!(state.sign_in.display_name, "Work Draft");
    assert_eq!(state.sign_in.from_email, "work@m41domain.example");
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: imap.mail.me.com:993")
    );
    assert_eq!(state.sign_in_seq, seq_before_snap);

    // Storage read failure banner still clears once an empty SnapshotLoaded(Ok) succeeds.
    state.error_banner = Some(String::from("Storage read failed"));
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 3,
            },
            accounts: Vec::new(),
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.error_banner, None);
    assert_eq!(state.sign_in.email, "new@icloud.com");
    assert_eq!(state.sign_in_seq, seq_before_snap);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
