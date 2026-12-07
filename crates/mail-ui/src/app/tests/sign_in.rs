//! Tests for boot surface selection, shutdown guards, Sign In presets/flows, and core event streaming.

use std::sync::Arc;

use iced::futures::StreamExt;
use iced_runtime::{Action, window as runtime_window};
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountRemovalInspection, AppSettings, AppSnapshot, ProviderKind, SenderIdentityId,
    TlsMode,
};
use mail_core::error::CoreError;
use mail_core::presets::ICLOUD_RULE4_HINT;
use mail_core::service::{CoreEvent, RefreshSignal};

use super::{boot_test_core, drive_output, drive_single_task, dummy_account};
use crate::app::modal::{ConfirmationModal, FocusTarget};
use crate::app::widgets::account_monogram;
use crate::app::{ActiveSurface, AppState, CoreSubKey, Message, core_event_stream};

#[tokio::test]
async fn app_state_selects_sign_in_when_empty_and_mailbox_when_account_present() {
    let (root, paths, _creds, core) = boot_test_core("boot", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.view_error_banner().is_none());

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 1,
            },
            accounts: vec![dummy_account()],
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    let _ = state.update(Message::WindowResized(iced::Size::new(720.0, 540.0)));
    assert_eq!(state.window_width, 720.0);

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Err(String::from("io error")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));
    assert!(state.view_error_banner().is_some());

    // Preferences also renders the error banner without hiding storage errors.
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    drop(state.view());
    assert!(state.view_error_banner().is_some());

    std::fs::write(paths.tmp_dir().join("pending.tmp"), b"x").expect("write tmp");
    let win_id = iced::window::Id::unique();
    let close_req_task = state.update(Message::CloseRequested(win_id));
    assert!(state.shutting_down);
    assert_eq!(close_req_task.units(), 1);

    assert_eq!(
        state
            .update(Message::CoreControl(CoreEvent::SnapshotReady))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::CoreRefresh(RefreshSignal::SnapshotChanged))
            .units(),
        0
    );
    assert_eq!(state.update(Message::CloseRequested(win_id)).units(), 0);
    assert_eq!(
        state
            .update(Message::SnapshotLoaded(
                state.snapshot_seq,
                Err(String::from("ignored")),
            ))
            .units(),
        0
    );

    // Post-CloseRequested guards suppress ConnectSubmitted and AddAccountCompleted tasks/banner writes.
    state.sign_in.connecting = false;
    assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);
    assert!(!state.sign_in.connecting);

    state.sign_in.connecting = true;
    let cur_seq = state.sign_in_seq;
    assert_eq!(
        state
            .update(Message::AddAccountCompleted(cur_seq, Ok(dummy_account())))
            .units(),
        0
    );
    assert!(!state.sign_in.connecting);

    state.sign_in.connecting = true;
    assert_eq!(
        state
            .update(Message::AddAccountCompleted(
                cur_seq,
                Err(String::from("ignored-err")),
            ))
            .units(),
        0
    );
    assert!(!state.sign_in.connecting);
    assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));

    // Post-CloseRequested guards suppress Preferences, Edit, Test, and Identity handlers.
    let existing_acct = state.snapshot.accounts[0].account_id.clone();
    let existing_ident = SenderIdentityId::new_v7();
    let surface_before = state.surface;
    assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
    assert_eq!(
        state
            .update(Message::OpenEditAccount(existing_acct.clone()))
            .units(),
        0
    );
    assert_eq!(state.surface, surface_before);

    assert_eq!(
        state
            .update(Message::TestAccountConnection(existing_acct.clone()))
            .units(),
        0
    );
    assert!(state.testing_accounts.is_empty());
    assert_eq!(
        state
            .update(Message::AddIdentitySubmitted(existing_acct.clone()))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::SetDefaultIdentity(
                existing_acct.clone(),
                existing_ident.clone(),
            ))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::DeleteIdentity(
                existing_acct.clone(),
                existing_ident,
            ))
            .units(),
        0
    );

    state.sign_in.connecting = true;
    assert_eq!(
        state
            .update(Message::UpdateAccountCompleted(
                cur_seq,
                Ok(dummy_account()),
            ))
            .units(),
        0
    );
    assert!(!state.sign_in.connecting);

    state.sign_in.connecting = true;
    assert_eq!(
        state
            .update(Message::UpdateAccountCompleted(
                cur_seq,
                Err(String::from("ignored-edit-err")),
            ))
            .units(),
        0
    );
    assert!(!state.sign_in.connecting);
    assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));

    let test_seq = state.next_test_seq(&existing_acct);
    state
        .testing_accounts
        .insert(existing_acct.clone(), test_seq);
    assert_eq!(
        state
            .update(Message::TestAccountConnectionCompleted(
                existing_acct.clone(),
                test_seq,
                Ok(()),
            ))
            .units(),
        0
    );
    assert!(!state.testing_accounts.contains_key(&existing_acct));
    assert!(!state.account_statuses.contains_key(&existing_acct));

    state
        .identity_drafts
        .entry(existing_acct.clone())
        .or_default()
        .busy = true;
    assert_eq!(
        state
            .update(Message::AccountPreferenceUpdated(
                existing_acct.clone(),
                true,
                Ok(dummy_account()),
            ))
            .units(),
        0
    );
    assert!(
        !state
            .identity_drafts
            .get(&existing_acct)
            .expect("draft")
            .busy
    );

    state
        .identity_drafts
        .entry(existing_acct.clone())
        .or_default()
        .busy = true;
    assert_eq!(
        state
            .update(Message::AccountPreferenceUpdated(
                existing_acct.clone(),
                false,
                Err(String::from("ignored-pref-err")),
            ))
            .units(),
        0
    );
    let shut_draft = state.identity_drafts.get(&existing_acct).expect("draft");
    assert!(!shut_draft.busy);
    assert!(shut_draft.error.is_none());

    // Post-CloseRequested guards suppress all 7 removal and confirmation-modal handlers.
    assert_eq!(
        state
            .update(Message::RequestRemoveAccount(existing_acct.clone()))
            .units(),
        0
    );
    assert!(state.inspecting_removal.is_none());

    assert_eq!(
        state
            .update(Message::CoreControl(CoreEvent::AccountRemoved(
                existing_acct.clone(),
            )))
            .units(),
        0
    );
    assert_eq!(state.snapshot.accounts.len(), 1);
    assert_eq!(state.surface, surface_before);

    state.surface = ActiveSurface::Preferences;
    state.restored_focus = Some(FocusTarget::RemoveAccountButton(existing_acct.clone()));
    assert_eq!(state.update(Message::ActivateRestoredFocus).units(), 0);
    assert!(state.inspecting_removal.is_none());
    state.restored_focus = None;

    let shut_insp = AccountRemovalInspection {
        account_id: existing_acct.clone(),
        display_name: String::from("Personal"),
        unsent_drafts_count: 1,
        pending_outbox_count: 0,
    };
    state.inspecting_removal = Some((existing_acct.clone(), 41));
    assert_eq!(
        state
            .update(Message::AccountRemovalInspected(
                existing_acct.clone(),
                41,
                Ok(shut_insp.clone()),
            ))
            .units(),
        0
    );
    assert!(state.inspecting_removal.is_none());
    assert!(state.modal.is_none());

    state.inspecting_removal = Some((existing_acct.clone(), 42));
    assert_eq!(
        state
            .update(Message::AccountRemovalInspected(
                existing_acct.clone(),
                42,
                Err(String::from("ignored-inspect-err")),
            ))
            .units(),
        0
    );
    assert!(state.inspecting_removal.is_none());
    assert!(!state.account_statuses.contains_key(&existing_acct));

    state.modal = Some(ConfirmationModal::for_remove_account(shut_insp));
    assert_eq!(state.update(Message::ModalConfirmed).units(), 0);
    assert!(!state.modal.as_ref().expect("modal").busy);

    state.modal.as_mut().expect("modal").busy = true;
    assert_eq!(
        state
            .update(Message::RemoveAccountCompleted(
                existing_acct.clone(),
                Ok(()),
            ))
            .units(),
        0
    );
    assert!(!state.modal.as_ref().expect("modal").busy);
    assert_eq!(state.snapshot.accounts.len(), 1);

    state.modal.as_mut().expect("modal").busy = true;
    assert_eq!(
        state
            .update(Message::RemoveAccountCompleted(
                existing_acct.clone(),
                Err(String::from("ignored-remove-err")),
            ))
            .units(),
        0
    );
    let shut_modal = state.modal.as_ref().expect("modal");
    assert!(!shut_modal.busy);
    assert!(shut_modal.error.is_none());
    state.modal = None;
    state.surface = surface_before;

    let shutdown_msg = drive_output(close_req_task).await;
    assert!(matches!(
        shutdown_msg,
        Message::ShutdownCompleted(id, Ok(())) if id == win_id
    ));
    assert!(!paths.tmp_dir().join("pending.tmp").exists());

    let close_window_task = state.update(shutdown_msg);
    assert_eq!(close_window_task.units(), 1);
    match drive_single_task(close_window_task).await {
        Action::Window(runtime_window::Action::Close(id)) => assert_eq!(id, win_id),
        other => panic!("expected window close action, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sign_in_presets_servers_disclosure_busy_guard_and_happy_path_transition() {
    let (root, _paths, creds, core) = boot_test_core("sign-in-ok", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    // Defaults to iCloud with Rule 4 hint.
    assert_eq!(state.sign_in.provider, ProviderKind::ICloud);
    assert_eq!(state.sign_in.active_hint(), Some(ICLOUD_RULE4_HINT));
    assert_eq!(state.sign_in.imap_host, "imap.mail.me.com");
    assert_eq!(state.sign_in.smtp_port, "587");
    assert!(!state.sign_in.servers_expanded);

    // Switch through Fastmail, Gmail, Custom, and back to iCloud.
    let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
    assert_eq!(state.sign_in.imap_host, "imap.fastmail.com");
    assert_eq!(state.sign_in.smtp_port, "465");
    assert_eq!(state.sign_in.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(state.sign_in.active_hint(), None);
    assert!(!state.sign_in.servers_expanded);

    let _ = state.update(Message::SelectPreset(ProviderKind::Gmail));
    assert_eq!(state.sign_in.imap_host, "imap.gmail.com");
    assert_eq!(state.sign_in.smtp_port, "587");
    assert_eq!(state.sign_in.active_hint(), None);
    assert!(!state.sign_in.servers_expanded);

    let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
    assert_eq!(state.sign_in.imap_host, "");
    assert_eq!(state.sign_in.smtp_host, "");
    assert_eq!(state.sign_in.imap_port, "993");
    assert_eq!(state.sign_in.smtp_port, "587");
    assert!(state.sign_in.servers_expanded);

    let _ = state.update(Message::SelectPreset(ProviderKind::ICloud));
    assert!(state.sign_in.servers_expanded);
    let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new(
        "abcd-efgh-ijkl-mnop",
    )));
    let _ = state.update(Message::DisplayNameChanged(String::from("M41")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "hello@m41domain.example",
    )));
    let _ = state.update(Message::ToggleServers);
    assert!(!state.sign_in.servers_expanded);
    let _ = state.update(Message::ToggleServers);
    assert!(state.sign_in.servers_expanded);
    let _ = state.update(Message::ImapUsernameChanged(String::from("alice")));
    assert_eq!(state.sign_in.imap_username, "alice");
    assert_eq!(state.sign_in.smtp_username, "alice@icloud.com");

    // Start an earlier empty snapshot reload before Connect completes to test stale-snapshot rejection.
    let stale_reload_task = state.update(Message::CoreControl(CoreEvent::SnapshotReady));
    let stale_snap_msg = drive_output(stale_reload_task).await;

    // Submit Connect -> enters busy state; duplicate submit is ignored.
    let submit_task = state.update(Message::ConnectSubmitted);
    assert!(state.sign_in.connecting);
    assert_eq!(submit_task.units(), 1);
    assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);

    let completed_msg = drive_output(submit_task).await;
    assert!(matches!(
        completed_msg,
        Message::AddAccountCompleted(_, Ok(_))
    ));

    // AddAccountCompleted(Ok) immediately transitions to MailboxList and resets SignInForm before reload finishes.
    let reload_task = state.update(completed_msg);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(!state.sign_in.connecting);
    assert!(state.sign_in.password.expose_secret().is_empty());
    assert!(state.sign_in.email.is_empty());
    assert_eq!(creds.len(), 2);
    assert_eq!(
        state
            .active_account()
            .expect("immediate active account")
            .display_name,
        "M41"
    );

    // Stale empty snapshot from before AddAccountCompleted must NOT overwrite accounts or bounce to SignIn.
    let _ = state.update(stale_snap_msg);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.snapshot.accounts.len(), 1);

    let snap_msg = drive_output(reload_task).await;
    let _ = state.update(snap_msg);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    let active = state.active_account().expect("active account");
    assert_eq!(active.display_name, "M41");
    assert_eq!(account_monogram(&active.display_name), "M");

    // Navigate to Preferences and back to Inbox cleanly.
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.update(Message::BackToInbox);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn email_placeholder_follows_preset_without_mutating_entered_email() {
    use crate::app::sign_in::SignInForm;
    use mail_core::presets::{ALL_PROVIDERS, preset_for};

    let mut form = SignInForm::new();
    form.set_email(String::from("alice@example.com"));

    for kind in ALL_PROVIDERS {
        form.select_preset(kind);
        assert_eq!(form.email_placeholder(), preset_for(kind).email_placeholder);
        assert_eq!(form.email, "alice@example.com");
    }
}

#[tokio::test]
async fn selecting_custom_preset_auto_expands_servers_without_affecting_other_presets() {
    let (root, _paths, _creds, core) = boot_test_core("custom-expand", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    assert!(!state.sign_in.servers_expanded);
    let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
    assert!(!state.sign_in.servers_expanded);

    let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
    assert!(state.sign_in.servers_expanded);
    drop(state.view());

    // Switching to another preset leaves servers_expanded untouched until toggled manually.
    let _ = state.update(Message::SelectPreset(ProviderKind::Gmail));
    assert!(state.sign_in.servers_expanded);
    let _ = state.update(Message::ToggleServers);
    assert!(!state.sign_in.servers_expanded);
    let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
    assert!(state.sign_in.servers_expanded);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sign_in_failure_shows_inline_banner_and_preserves_entered_fields() {
    let auth_err = CoreError::AuthRejected {
        host: String::from("imap.mail.me.com"),
        port: 993,
    };
    let (root, _paths, creds, core) = boot_test_core("sign-in-err", Err(auth_err), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("wrong-pass")));
    let _ = state.update(Message::DisplayNameChanged(String::from("M41")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "hello@m41domain.example",
    )));

    // Port 0 rejected before calling core, preserving fields.
    let _ = state.update(Message::ImapPortChanged(String::from("0")));
    let bad_port_task = state.update(Message::ConnectSubmitted);
    assert_eq!(bad_port_task.units(), 0);
    assert_eq!(state.error_banner.as_deref(), Some("Invalid IMAP port"));
    assert_eq!(state.sign_in.email, "alice@icloud.com");
    assert_eq!(state.sign_in.password.expose_secret(), "wrong-pass");

    // Restore valid port -> live auth rejection preserves all inputs and writes nothing.
    let _ = state.update(Message::ImapPortChanged(String::from("993")));
    let task_val = state.update(Message::ConnectSubmitted);
    let completed = drive_output(task_val).await;
    let _ = state.update(completed);

    assert!(!state.sign_in.connecting);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: imap.mail.me.com:993")
    );
    assert_eq!(state.sign_in.email, "alice@icloud.com");
    assert_eq!(state.sign_in.password.expose_secret(), "wrong-pass");
    assert_eq!(state.sign_in.display_name, "M41");
    assert_eq!(state.sign_in.from_email, "hello@m41domain.example");
    assert!(creds.is_empty());
    assert!(core.snapshot().await.expect("snap").accounts.is_empty());

    // An empty SnapshotLoaded(Ok) arriving on SignIn must NOT wipe an active Sign In error banner.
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
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Auth rejected: imap.mail.me.com:993")
    );

    // Storage read failure banner on SignIn IS cleared once SnapshotLoaded(Ok) succeeds.
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Err(String::from("read fail")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));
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

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn active_account_preferences_retention_preset_field_preservation_servers_overrides_and_password_redaction()
{
    // Message::PasswordChanged Debug must redact raw secret.
    let pw_msg = Message::PasswordChanged(SecretString::new("top-secret-pw"));
    let debug_str = format!("{pw_msg:?}");
    assert!(debug_str.contains("[REDACTED]"));
    assert!(!debug_str.contains("top-secret-pw"));

    let (root, _paths, _creds, core) = boot_test_core("edge-cases", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    // SelectPreset preserves filled user fields, and EmailChanged preserves non-whitespace custom overrides.
    let _ = state.update(Message::EmailChanged(String::from("alice@example.com")));
    let _ = state.update(Message::PasswordChanged(SecretString::new("keep-pass")));
    let _ = state.update(Message::DisplayNameChanged(String::from("Alice")));
    let _ = state.update(Message::FromEmailChanged(String::from(
        "alice@custom.example",
    )));

    // Whitespace-only username input must NOT lock in a custom override.
    let _ = state.update(Message::ImapUsernameChanged(String::from("   ")));
    let _ = state.update(Message::SmtpUsernameChanged(String::from("  ")));
    let _ = state.update(Message::EmailChanged(String::from("bob@example.com")));
    assert_eq!(state.sign_in.imap_username, "bob@example.com");
    assert_eq!(state.sign_in.smtp_username, "bob@example.com");

    // Real custom overrides survive subsequent EmailChanged and SelectPreset.
    let _ = state.update(Message::ImapUsernameChanged(String::from("imap-custom")));
    let _ = state.update(Message::SmtpUsernameChanged(String::from("smtp-custom")));
    let _ = state.update(Message::EmailChanged(String::from("carol@example.com")));
    assert_eq!(state.sign_in.imap_username, "imap-custom");
    assert_eq!(state.sign_in.smtp_username, "smtp-custom");

    let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
    assert_eq!(state.sign_in.email, "carol@example.com");
    assert_eq!(state.sign_in.password.expose_secret(), "keep-pass");
    assert_eq!(state.sign_in.display_name, "Alice");
    assert_eq!(state.sign_in.from_email, "alice@custom.example");
    assert!(state.sign_in.servers_expanded);

    // Customize all Servers fields and verify persisted values after Connect.
    let _ = state.update(Message::ImapHostChanged(String::from("imap.custom.test")));
    let _ = state.update(Message::ImapPortChanged(String::from("1993")));
    let _ = state.update(Message::ImapTlsModeSelected(TlsMode::RequiredStartTls));
    let _ = state.update(Message::SmtpHostChanged(String::from("smtp.custom.test")));
    let _ = state.update(Message::SmtpPortChanged(String::from("2465")));
    let _ = state.update(Message::SmtpTlsModeSelected(TlsMode::ImplicitTls));

    let submit_task = state.update(Message::ConnectSubmitted);
    let completed = drive_output(submit_task).await;
    let reload_task = state.update(completed);
    let snap_msg = drive_output(reload_task).await;
    let _ = state.update(snap_msg);

    let persisted = state.active_account().expect("persisted account");
    assert_eq!(persisted.imap_host, "imap.custom.test");
    assert_eq!(persisted.imap_port, 1993);
    assert_eq!(persisted.imap_tls_mode, TlsMode::RequiredStartTls);
    assert_eq!(persisted.imap_username, "imap-custom");
    assert_eq!(persisted.smtp_host, "smtp.custom.test");
    assert_eq!(persisted.smtp_port, 2465);
    assert_eq!(persisted.smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(persisted.smtp_username, "smtp-custom");

    // active_account resolution with 2 accounts: default -> 2nd, None -> 1st, unknown -> 1st.
    let acct1 = dummy_account();
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Work");

    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);

    // SnapshotLoaded(Ok) with non-empty accounts preserves ActiveSurface::Preferences.
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: Some(acct2.account_id.clone()),
                updated_at_ms: 10,
            },
            accounts: vec![acct1.clone(), acct2.clone()],
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::Preferences);
    assert_eq!(
        state.active_account().expect("2nd account").account_id,
        acct2.account_id
    );

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 11,
            },
            accounts: vec![acct1.clone(), acct2.clone()],
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(
        state.active_account().expect("fallback to 1st").account_id,
        acct1.account_id
    );

    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: Some(AccountId::new_v7()),
                updated_at_ms: 12,
            },
            accounts: vec![acct1.clone(), acct2],
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(
        state
            .active_account()
            .expect("unknown default falls back to 1st")
            .account_id,
        acct1.account_id
    );

    // SnapshotLoaded(Ok) with empty accounts switches from Preferences back to SignIn.
    let _ = state.update(Message::SnapshotLoaded(
        state.snapshot_seq,
        Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 13,
            },
            accounts: Vec::new(),
            outbox_items: Vec::new(),
        }),
    ));
    assert_eq!(state.surface, ActiveSurface::SignIn);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn core_event_stream_delivers_control_refresh_and_lagged_coalescing() {
    let (root, _paths, _creds, core) = boot_test_core("stream", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    let mut event_stream = Box::pin(core_event_stream(&CoreSubKey(Arc::clone(&core))));

    let first = event_stream.next().await.expect("initial control event");
    assert!(matches!(
        first,
        Message::CoreControl(CoreEvent::SnapshotReady)
    ));
    let reload_task = state.update(first);
    let loaded_msg = drive_output(reload_task).await;
    assert!(matches!(loaded_msg, Message::SnapshotLoaded(_, Ok(_))));
    let _ = state.update(loaded_msg);

    core.notify_refresh(RefreshSignal::SnapshotChanged);
    let second = event_stream.next().await.expect("refresh event");
    assert!(matches!(
        second,
        Message::CoreRefresh(RefreshSignal::SnapshotChanged)
    ));
    let refresh_task = state.update(second);
    let refresh_loaded = drive_output(refresh_task).await;
    assert!(matches!(refresh_loaded, Message::SnapshotLoaded(_, Ok(_))));

    for _ in 0..80 {
        core.notify_refresh(RefreshSignal::SnapshotChanged);
    }
    let lagged = event_stream.next().await.expect("coalesced lagged refresh");
    assert!(matches!(
        lagged,
        Message::CoreRefresh(RefreshSignal::SnapshotChanged)
    ));
    let lagged_task = state.update(lagged);
    let lagged_loaded = drive_output(lagged_task).await;
    assert!(matches!(lagged_loaded, Message::SnapshotLoaded(_, Ok(_))));

    drop(event_stream);
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
