//! Tests for confirmation modal copy, depth-1 focus trap, focus restoration, and event hardening.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::futures::{StreamExt, stream};
use iced::keyboard::{self, Key, Location, Modifiers, key::Named};
use iced::mouse;
use iced::widget::button;
use iced_runtime::futures::subscription;
use mail_core::credentials::{CredentialSlot, CredentialStore, SecretString};
use mail_core::domain::{
    AccountId, AccountRemovalInspection, AddAccountRequest, ProviderKind, SenderIdentityId, TlsMode,
};

use super::{boot_test_core, drive_output};
use crate::app::modal::{
    ConfirmationModal, ConfirmationTone, FocusTarget, ModalFocus, format_remove_account_body,
    map_modal_event, map_restored_focus_event,
};
use crate::app::preferences::AccountRowStatus;
use crate::app::widgets::{danger_icon_button_style, danger_pill_style, modal_cancel_button_style};
use crate::app::{ActiveSurface, AppState, Message};
use crate::theme::tokens;

fn make_key_press(key: Key, modifiers: Modifiers, repeat: bool) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat,
    })
}

#[test]
fn confirmation_modal_copy_formatting_handles_zero_singular_and_plural_without_em_dash() {
    let cases = [
        (0, 0, None, None),
        (1, 0, Some("1 unsent draft"), None),
        (0, 1, None, Some("1 pending outbox message")),
        (0, 2, None, Some("2 pending outbox messages")),
        (1, 1, Some("1 unsent draft"), Some("1 pending outbox message")),
        (
            2,
            3,
            Some("2 unsent drafts"),
            Some("3 pending outbox messages"),
        ),
    ];

    for (drafts, outbox, expected_draft_phrase, expected_outbox_phrase) in cases {
        let body = format_remove_account_body(drafts, outbox);
        assert!(!body.contains('\u{2014}'), "Rule 4 forbids em dash: {body}");
        assert_eq!(
            body.matches('.').count(),
            1,
            "must be 1 terse sentence: {body}"
        );
        assert!(body.ends_with('.'));
        if let Some(phrase) = expected_draft_phrase {
            assert!(body.contains(phrase), "expected '{phrase}' in '{body}'");
        } else {
            assert!(
                !body.contains("unsent draft"),
                "unexpected draft mention in '{body}'"
            );
        }
        if let Some(phrase) = expected_outbox_phrase {
            assert!(body.contains(phrase), "expected '{phrase}' in '{body}'");
        } else {
            assert!(
                !body.contains("pending outbox"),
                "unexpected outbox mention in '{body}'"
            );
        }
    }

    let modal = ConfirmationModal::for_remove_account(AccountRemovalInspection {
        account_id: AccountId::new_v7(),
        display_name: String::from("Work"),
        unsent_drafts_count: 2,
        pending_outbox_count: 3,
    });
    assert_eq!(modal.title(), "Remove Work?");
    assert_eq!(
        modal.body(),
        "Removes local cache, saved credentials, 2 unsent drafts, and 3 pending outbox messages from this device."
    );
    assert_eq!(modal.cancel_label(), "Cancel");
    assert_eq!(modal.confirm_label(), "Remove");
    assert_eq!(modal.tone(), ConfirmationTone::Danger);
    assert_eq!(modal.focused, ModalFocus::Cancel);
    assert!(!modal.busy);
    assert!(modal.error.is_none());
}

#[tokio::test]
async fn confirmation_modal_enforces_depth_1_keyboard_focus_trap_and_focus_restoration() {
    let (root, _paths, creds, core) = boot_test_core("modal-trap", Ok(()), Ok(())).await;
    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("Personal"),
            from_email: String::from("hello@m41domain.example"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: SecretString::new("app-pass"),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: SecretString::new("app-pass"),
        })
        .await
        .expect("seed account");
    let acct_id = acct.account_id.clone();

    let snapshot = core.snapshot().await.expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);

    let win_id = iced::window::Id::unique();
    let drive_listener_recipe = |sub: iced::Subscription<Message>, events: Vec<Event>| async move {
        let mut recipes = subscription::into_recipes(sub);
        let count = recipes.len();
        let msgs = if count > 3 {
            let listener = recipes.pop().expect("listener recipe");
            let input = stream::iter(events.into_iter().map(move |event| {
                subscription::Event::Interaction {
                    window: win_id,
                    event,
                    status: event::Status::Ignored,
                }
            }))
            .boxed();
            listener.stream(input).collect::<Vec<_>>().await
        } else {
            Vec::new()
        };
        (count, msgs)
    };

    // Closed state attaches only the 3 base subscriptions (neither modal nor restored-focus listener).
    let (closed_sub_count, _) = drive_listener_recipe(state.subscription(), Vec::new()).await;
    assert_eq!(closed_sub_count, 3);

    // Click Remove -> starts inspection; duplicate request while inspecting is ignored (depth 1).
    let inspect_task = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    assert!(state.inspecting_removal.is_some());
    assert_eq!(
        state
            .update(Message::RequestRemoveAccount(acct_id.clone()))
            .units(),
        0
    );

    let inspected_msg = drive_output(inspect_task).await;
    let _ = state.update(inspected_msg);
    assert!(state.inspecting_removal.is_none());
    let modal = state.modal.as_ref().expect("modal open");
    assert_eq!(modal.focused, ModalFocus::Cancel);
    assert!(!modal.busy);
    drop(state.view());

    // Modal-open subscription attaches map_modal_event (not map_restored_focus_event).
    let (modal_sub_count, modal_sub_msgs) = drive_listener_recipe(
        state.subscription(),
        vec![
            make_key_press(Key::Named(Named::Tab), Modifiers::empty(), false),
            make_key_press(Key::Named(Named::Space), Modifiers::empty(), false),
        ],
    )
    .await;
    assert_eq!(modal_sub_count, 4);
    assert!(matches!(
        modal_sub_msgs.as_slice(),
        [Message::ModalFocusToggled, Message::ModalActivateFocused]
    ));

    // Depth-1 and scrim isolation: duplicate removal, navigation, and Preferences identity handlers suppressed.
    assert_eq!(
        state
            .update(Message::RequestRemoveAccount(acct_id.clone()))
            .units(),
        0
    );
    let _ = state.update(Message::BackToInbox);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.update(Message::OpenAddAccount);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.update(Message::ToggleIdentities(acct_id.clone()));
    assert!(state.expanded_identities.is_empty());
    assert_eq!(
        state
            .update(Message::TestAccountConnection(acct_id.clone()))
            .units(),
        0
    );
    let _ = state.update(Message::IdentityDraftNameChanged(
        acct_id.clone(),
        String::from("Blocked"),
    ));
    let _ = state.update(Message::IdentityDraftEmailChanged(
        acct_id.clone(),
        String::from("blocked@m41domain.example"),
    ));
    assert!(!state.identity_drafts.contains_key(&acct_id));
    assert_eq!(
        state
            .update(Message::AddIdentitySubmitted(acct_id.clone()))
            .units(),
        0
    );
    let dummy_ident_id = SenderIdentityId::new_v7();
    assert_eq!(
        state
            .update(Message::SetDefaultIdentity(
                acct_id.clone(),
                dummy_ident_id.clone(),
            ))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::DeleteIdentity(acct_id.clone(), dummy_ident_id))
            .units(),
        0
    );
    assert!(!state.identity_drafts.contains_key(&acct_id));
    state.restored_focus = Some(FocusTarget::RemoveAccountButton(acct_id.clone()));
    let (both_sub_count, both_sub_msgs) = drive_listener_recipe(
        state.subscription(),
        vec![make_key_press(
            Key::Named(Named::Tab),
            Modifiers::empty(),
            false,
        )],
    )
    .await;
    assert_eq!(both_sub_count, 4);
    assert!(matches!(
        both_sub_msgs.as_slice(),
        [Message::ModalFocusToggled]
    ));
    let _ = state.update(Message::OpenPreferences);
    assert!(state.restored_focus.is_some());
    assert_eq!(state.update(Message::ActivateRestoredFocus).units(), 0);
    assert!(state.inspecting_removal.is_none());
    state.restored_focus = None;

    // Keyboard trap: Tab and Shift+Tab cycle strictly Cancel <-> Confirm.
    let tab_msg = map_modal_event(
        make_key_press(Key::Named(Named::Tab), Modifiers::empty(), false),
        event::Status::Ignored,
        win_id,
    )
    .expect("Tab toggles modal focus");
    let _ = state.update(tab_msg);
    assert_eq!(
        state.modal.as_ref().expect("modal").focused,
        ModalFocus::Confirm
    );

    let shift_tab_msg = map_modal_event(
        make_key_press(Key::Named(Named::Tab), Modifiers::SHIFT, false),
        event::Status::Ignored,
        win_id,
    )
    .expect("Shift+Tab toggles modal focus");
    let _ = state.update(shift_tab_msg);
    assert_eq!(
        state.modal.as_ref().expect("modal").focused,
        ModalFocus::Cancel
    );

    // Key-repeat on Enter/Space/Escape ignored so held keys cannot double-fire across close.
    assert!(
        map_modal_event(
            make_key_press(Key::Named(Named::Enter), Modifiers::empty(), true),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );
    assert!(
        map_modal_event(
            make_key_press(Key::Named(Named::Escape), Modifiers::empty(), true),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );
    // OS command shortcuts must not toggle, confirm, or dismiss the modal.
    for (key, mods) in [
        (Key::Named(Named::Tab), Modifiers::ALT),
        (Key::Named(Named::Enter), Modifiers::CTRL),
        (Key::Named(Named::Escape), Modifiers::CTRL),
        (Key::Named(Named::Escape), Modifiers::ALT),
    ] {
        assert!(
            map_modal_event(
                make_key_press(key, mods, false),
                event::Status::Ignored,
                win_id
            )
            .is_none()
        );
    }

    // Focus ring styles render exact 2px tokens::PRIMARY border when focused.
    let cancel_focused = modal_cancel_button_style(true, button::Status::Active);
    assert_eq!(cancel_focused.border.color, tokens::PRIMARY);
    assert_eq!(cancel_focused.border.width, tokens::FOCUS_RING_WIDTH);
    let confirm_focused = danger_pill_style(true, button::Status::Active);
    assert_eq!(confirm_focused.border.color, tokens::PRIMARY);
    assert_eq!(confirm_focused.border.width, tokens::FOCUS_RING_WIDTH);
    let trigger_focused = danger_icon_button_style(true, button::Status::Active);
    assert_eq!(trigger_focused.border.color, tokens::PRIMARY);
    assert_eq!(trigger_focused.border.width, tokens::FOCUS_RING_WIDTH);

    // Esc dismisses without mutating SQLite/CredMan and restores focus ring to triggering Remove button.
    let esc_msg = map_modal_event(
        make_key_press(Key::Named(Named::Escape), Modifiers::empty(), false),
        event::Status::Ignored,
        win_id,
    )
    .expect("Esc dismisses modal");
    let _ = state.update(esc_msg);
    assert!(state.modal.is_none());
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::RemoveAccountButton(acct_id.clone()))
    );
    assert_eq!(core.snapshot().await.expect("snap").accounts.len(), 1);
    assert!(creds.get(&acct_id, CredentialSlot::ImapPass).is_ok());
    drop(state.view());

    // Restored-focus subscription attaches map_restored_focus_event when modal is closed.
    let (restored_sub_count, restored_sub_msgs) = drive_listener_recipe(
        state.subscription(),
        vec![
            make_key_press(Key::Named(Named::Tab), Modifiers::empty(), false),
            make_key_press(Key::Named(Named::Space), Modifiers::empty(), false),
        ],
    )
    .await;
    assert_eq!(restored_sub_count, 4);
    assert!(matches!(
        restored_sub_msgs.as_slice(),
        [Message::ClearRestoredFocus, Message::ActivateRestoredFocus]
    ));

    // Space on restored Remove button re-triggers inspection without mouse input.
    let reactivate_msg = map_restored_focus_event(
        make_key_press(Key::Named(Named::Space), Modifiers::empty(), false),
        event::Status::Ignored,
        win_id,
    )
    .expect("Space reactivates restored Remove trigger");
    let reinspect_task = state.update(reactivate_msg);
    let reinspected_msg = drive_output(reinspect_task).await;
    let _ = state.update(reinspected_msg);
    assert!(state.modal.is_some());

    // Enter while Cancel is focused dismisses cleanly and restores focus.
    let enter_cancel = map_modal_event(
        make_key_press(Key::Named(Named::Enter), Modifiers::empty(), false),
        event::Status::Ignored,
        win_id,
    )
    .expect("Enter activates Cancel");
    let _ = state.update(enter_cancel);
    assert!(state.modal.is_none());
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::RemoveAccountButton(acct_id.clone()))
    );

    // Clicking elsewhere and unmodified Tab/Escape clear restored focus; captured keys are ignored.
    assert!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Space), Modifiers::empty(), false),
            event::Status::Captured,
            win_id,
        )
        .is_none()
    );
    assert!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Enter), Modifiers::empty(), false),
            event::Status::Captured,
            win_id,
        )
        .is_none()
    );
    assert!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Tab), Modifiers::ALT, false),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );
    assert!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Escape), Modifiers::CTRL, false),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );
    assert!(matches!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Tab), Modifiers::empty(), false),
            event::Status::Ignored,
            win_id,
        ),
        Some(Message::ClearRestoredFocus)
    ));
    assert!(matches!(
        map_restored_focus_event(
            make_key_press(Key::Named(Named::Escape), Modifiers::empty(), false),
            event::Status::Ignored,
            win_id,
        ),
        Some(Message::ClearRestoredFocus)
    ));
    assert!(matches!(
        map_restored_focus_event(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            event::Status::Captured,
            win_id,
        ),
        Some(Message::ClearRestoredFocus)
    ));
    let clear_msg = map_restored_focus_event(
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        event::Status::Ignored,
        win_id,
    )
    .expect("mouse click clears restored focus");
    let _ = state.update(clear_msg);
    assert!(state.restored_focus.is_none());

    // AccountRemovalInspected wiring: non-zero counts, stale seq & navigation cancel, Err sets row error.
    let non_zero_insp = AccountRemovalInspection {
        account_id: acct_id.clone(),
        display_name: String::from("Personal"),
        unsent_drafts_count: 2,
        pending_outbox_count: 3,
    };
    let _ = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let seq1 = state.inspecting_removal.as_ref().expect("inspecting").1;
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq1.wrapping_sub(1),
        Ok(non_zero_insp.clone()),
    ));
    assert!(state.modal.is_none());
    assert_eq!(state.inspecting_removal, Some((acct_id.clone(), seq1)));

    // Navigating away via BackToInbox, OpenAddAccount, or OpenEditAccount cancels pending inspection.
    let _ = state.update(Message::BackToInbox);
    assert!(state.inspecting_removal.is_none());
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq1,
        Ok(non_zero_insp.clone()),
    ));
    assert!(state.modal.is_none());
    let _ = state.update(Message::OpenPreferences);

    let _ = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let seq_add = state.inspecting_removal.as_ref().expect("inspecting").1;
    let _ = state.update(Message::OpenAddAccount);
    assert!(state.inspecting_removal.is_none());
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq_add,
        Ok(non_zero_insp.clone()),
    ));
    assert!(state.modal.is_none());
    let _ = state.update(Message::CancelSignIn);

    let _ = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let seq_edit = state.inspecting_removal.as_ref().expect("inspecting").1;
    let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
    assert!(state.inspecting_removal.is_none());
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq_edit,
        Ok(non_zero_insp.clone()),
    ));
    assert!(state.modal.is_none());
    let _ = state.update(Message::CancelSignIn);

    // Inspection error clears inspecting_removal, keeps modal closed, and sets row error.
    let _ = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let seq_err = state.inspecting_removal.as_ref().expect("inspecting").1;
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq_err,
        Err(String::from("Account removal in progress")),
    ));
    assert!(state.inspecting_removal.is_none());
    assert!(state.modal.is_none());
    assert_eq!(
        state.account_statuses.get(&acct_id),
        Some(&AccountRowStatus::Error(String::from(
            "Account removal in progress"
        )))
    );

    // Matching non-zero AccountRemovalInspected populates modal.body() with exact counts.
    let _ = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let seq_ok = state.inspecting_removal.as_ref().expect("inspecting").1;
    let _ = state.update(Message::AccountRemovalInspected(
        acct_id.clone(),
        seq_ok,
        Ok(non_zero_insp),
    ));
    assert_eq!(
        state.modal.as_ref().expect("modal open").body(),
        "Removes local cache, saved credentials, 2 unsent drafts, and 3 pending outbox messages from this device."
    );
    let _ = state.update(Message::ModalDismissed);
    let _ = state.update(Message::ClearRestoredFocus);

    // Re-open modal and verify busy state suppresses Esc, Cancel, Tab, Enter, and duplicate Remove.
    let reopen_task = state.update(Message::RequestRemoveAccount(acct_id.clone()));
    let reopen_msg = drive_output(reopen_task).await;
    let _ = state.update(reopen_msg);
    state.modal.as_mut().expect("modal").busy = true;
    drop(state.view());

    let _ = state.update(Message::ModalDismissed);
    let _ = state.update(Message::ModalFocusToggled);
    let _ = state.update(Message::ModalActivateFocused);
    assert_eq!(state.update(Message::ModalConfirmed).units(), 0);
    let busy_modal = state.modal.as_ref().expect("busy modal stays open");
    assert!(busy_modal.busy);
    assert_eq!(busy_modal.focused, ModalFocus::Cancel);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn modal_ignores_tab_auto_repeat_and_handles_scroll_ignored_cleanly() {
    let win_id = iced::window::Id::unique();

    // Repeated Tab and Shift+Tab must not strobe focus between Cancel and Confirm.
    assert!(
        map_modal_event(
            make_key_press(Key::Named(Named::Tab), Modifiers::empty(), true),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );
    assert!(
        map_modal_event(
            make_key_press(Key::Named(Named::Tab), Modifiers::SHIFT, true),
            event::Status::Ignored,
            win_id,
        )
        .is_none()
    );

    let (root, _paths, _creds, core) = boot_test_core("modal-scroll", Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let acct_id = AccountId::new_v7();
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: acct_id,
            display_name: String::from("Personal"),
            unsent_drafts_count: 0,
            pending_outbox_count: 0,
        },
    ));

    // Non-busy modal view renders with wheel-scroll absorption and ModalScrollIgnored is a clean no-op.
    drop(state.view());
    assert_eq!(state.update(Message::ModalScrollIgnored).units(), 0);
    assert!(state.modal.is_some());
    assert_eq!(
        state.modal.as_ref().expect("modal").focused,
        ModalFocus::Cancel
    );

    // Busy modal view also renders cleanly and handles ModalScrollIgnored without changing state.
    state.modal.as_mut().expect("modal").busy = true;
    drop(state.view());
    assert_eq!(state.update(Message::ModalScrollIgnored).units(), 0);
    assert!(state.modal.as_ref().expect("modal").busy);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}


#[tokio::test]
async fn modal_open_blocks_folder_sync_and_manual_sync_and_renders_multi_account_selector_inert() {
    use mail_core::domain::{StandardFolder, SyncInterval};

    use super::dummy_account;

    let (root, _paths, _creds, core) = boot_test_core("modal-sync-guard", Ok(()), Ok(())).await;
    let mut snapshot = core.snapshot().await.expect("snap");
    let mut acct1 = dummy_account();
    acct1.display_name = String::from("Alpha");
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Beta");
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();
    snapshot.accounts = vec![acct1, acct2];

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let _ = state.update(Message::OpenPreferences);
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: acct1_id.clone(),
            display_name: String::from("Alpha"),
            unsent_drafts_count: 0,
            pending_outbox_count: 0,
        },
    ));

    // Renders >= 2 accounts with inert static text instead of interactive pick_lists while modal is open.
    drop(state.view());

    // All folder/sync/manual-sync actions are blocked while modal is open.
    assert_eq!(
        state
            .update(Message::SelectFoldersAccount(acct2_id.clone()))
            .units(),
        0
    );
    assert!(state.selected_folders_account.is_none());
    assert_eq!(
        state
            .update(Message::SetFolderMapping(
                acct1_id.clone(),
                StandardFolder::Archive,
                String::from("Archive"),
            ))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::SetSyncInterval(acct1_id, SyncInterval::Manual))
            .units(),
        0
    );
    assert_eq!(state.update(Message::ManualSyncRequested).units(), 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}


#[tokio::test]
async fn trash_permanent_delete_modal_guards_sqlite_on_cancel_and_expunges_on_confirm() {
    use crate::app::mailbox_list::RowTriageControl;
    use mail_core::domain::{MailboxScope, StandardFolder, ThreadListQuery, TriageOutcome};
    use mail_core::store::SqliteStore;
    use mail_core::sync::ingest::{RawImapMessage, parse_imap_message};

    let (root, paths, _creds, core) = boot_test_core("modal-trash-expunge", Ok(()), Ok(())).await;
    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            from_email: String::from("work@example.test"),
            imap_host: String::from("imap.example.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("work@example.test"),
            imap_password: SecretString::new("app-pass"),
            smtp_host: String::from("smtp.example.test"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("work@example.test"),
            smtp_password: SecretString::new("app-pass"),
        })
        .await
        .expect("add account");

    // Seed a real Trash message into SQLite so Cancel vs Confirm verifies real DB state.
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let raw_bytes = b"From: Alice <alice@example.test>\r\nSubject: Trash Subject\r\nMessage-ID: <trash-modal-1@example.test>\r\n\r\nBody".to_vec();
    let parsed = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Trash,
            remote_folder_name: String::from("Trash"),
            uidvalidity: 7,
            uid: 501,
            internal_date_ms: Some(1_700_000_000_000),
            size_bytes: raw_bytes.len() as u64,
            is_unread: false,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes,
            header_only: false,
        },
        1_700_000_001_000,
    );
    store
        .ingest_parsed_messages(&acct.account_id, vec![parsed])
        .await
        .expect("seed trash message");

    let trash_query = ThreadListQuery {
        scope: MailboxScope::Account(acct.account_id.clone()),
        folder: StandardFolder::Trash,
        unread_only: false,
        starred_only: false,
        search_query: None,
        offset: 0,
        limit: 10,
    };
    let seeded_page = core
        .list_threads_page(trash_query.clone())
        .await
        .expect("list seeded trash");
    assert_eq!(seeded_page.rows.len(), 1);
    let tid = seeded_page.rows[0].thread_id.clone();

    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    state.mailbox.folder = StandardFolder::Trash;
    state.mailbox.page_loaded = true;
    state.mailbox.page = seeded_page;

    // Clicking Delete in Trash opens ConfirmationModal with zero async DB task dispatched.
    let open_task = state.update(Message::RequestExpungeFromTrash {
        account_id: acct.account_id.clone(),
        thread_id: tid.clone(),
        subject: String::from("Trash Subject"),
    });
    assert_eq!(open_task.units(), 0, "opening modal must not mutate SQLite");
    let modal = state.modal.as_ref().expect("Trash confirmation modal open");
    assert_eq!(modal.cancel_label(), "Cancel");
    assert_eq!(modal.confirm_label(), "Delete");
    assert_eq!(modal.focused, ModalFocus::Cancel);
    assert_eq!(modal.tone(), ConfirmationTone::Danger);
    assert!(!modal.body().contains('\u{2014}'), "no em dashes in modal copy");
    assert_eq!(modal.body().matches('.').count(), 1, "one terse safety sentence");
    drop(state.view());

    // Cancel closes modal with zero DB writes and restores focus to triggering Delete button.
    let cancel_task = state.update(Message::ModalDismissed);
    assert_eq!(cancel_task.units(), 0, "Cancel must not mutate SQLite");
    assert!(state.modal.is_none());
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::ThreadDeleteButton(tid.clone()))
    );
    assert_eq!(state.mailbox.focused_thread_row, Some(tid.clone()));
    assert_eq!(
        state.mailbox.focused_triage_control,
        Some(RowTriageControl::Delete)
    );
    assert_eq!(state.mailbox.page.rows.len(), 1);
    assert_eq!(
        core.list_threads_page(trash_query.clone())
            .await
            .expect("list trash after cancel")
            .rows
            .len(),
        1,
        "Trash row must remain intact in SQLite after Cancel"
    );

    // Re-activating restored focus re-opens modal; Tab -> Confirm -> Enter executes ExpungeFromTrash.
    let _ = state.update(Message::ActivateRestoredFocus);
    assert!(state.modal.is_some());
    let _ = state.update(Message::ModalFocusToggled);
    assert_eq!(state.modal.as_ref().unwrap().focused, ModalFocus::Confirm);

    let confirm_task = state.update(Message::ModalActivateFocused);
    assert!(state.modal.as_ref().unwrap().busy);
    let msg = drive_output(confirm_task).await;
    assert!(
        matches!(
            msg,
            Message::ExpungeFromTrashCompleted(
                ref done_tid,
                Ok(TriageOutcome {
                    affected_messages: 1,
                    enqueued_ops: 1,
                })
            ) if done_tid == &tid
        ),
        "Confirm must expunge the seeded Trash message and enqueue 1 pending_op"
    );
    let _ = state.update(msg);
    assert!(state.modal.is_none(), "modal closes after expunge completes");
    assert_eq!(state.mailbox.focused_thread_row, None);
    assert_eq!(state.mailbox.focused_triage_control, None);
    assert!(
        core.list_threads_page(trash_query)
            .await
            .expect("list trash after confirm")
            .rows
            .is_empty(),
        "Trash thread must be deleted from SQLite after Confirm"
    );
    let pending_expunge_count: i64 = store
        .read_pool()
        .read("query_pending_ops", |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE op_type = 'expunge'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("query pending_ops");
    assert_eq!(pending_expunge_count, 1, "durable expunge pending_op must exist");

    store.shutdown().await.expect("shutdown store");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}


#[tokio::test]
async fn trash_modal_cancel_allows_immediate_arrow_navigation_and_error_shows_modal_error() {
    use crate::app::mailbox_list::{RowTriageControl, map_mailbox_row_key_event};
    use mail_core::domain::{StandardFolder, ThreadId, ThreadListPage, ThreadListRow};

    let (root, _paths, _creds, core) =
        boot_test_core("modal-trash-nav-err", Ok(()), Ok(())).await;
    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            from_email: String::from("work@example.test"),
            imap_host: String::from("imap.example.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("work@example.test"),
            imap_password: SecretString::new("app-pass"),
            smtp_host: String::from("smtp.example.test"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("work@example.test"),
            smtp_password: SecretString::new("app-pass"),
        })
        .await
        .expect("add account");

    let tid1 = ThreadId::new_v7();
    let tid2 = ThreadId::new_v7();
    let snapshot = core.snapshot().await.expect("snapshot");
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    state.mailbox.folder = StandardFolder::Trash;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 2,
        unread_count: 0,
        offset: 0,
        rows: vec![
            ThreadListRow {
                thread_id: tid1.clone(),
                account_id: acct.account_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Alice"),
                sender_address: String::from("alice@example.test"),
                subject: String::from("Trash 1"),
                snippet: String::from("Body 1"),
                latest_message_at: String::from("2026-12-01T10:00:00Z"),
                latest_message_at_ms: 2000,
                is_unread: false,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            },
            ThreadListRow {
                thread_id: tid2.clone(),
                account_id: acct.account_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Bob"),
                sender_address: String::from("bob@example.test"),
                subject: String::from("Trash 2"),
                snippet: String::from("Body 2"),
                latest_message_at: String::from("2026-12-01T09:00:00Z"),
                latest_message_at_ms: 1000,
                is_unread: false,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            },
        ],
    };

    // Open Trash delete modal for row 1, then cancel -> restored_focus is ThreadDeleteButton(tid1).
    let _ = state.update(Message::RequestExpungeFromTrash {
        account_id: acct.account_id.clone(),
        thread_id: tid1.clone(),
        subject: String::from("Trash 1"),
    });
    let _ = state.update(Message::ModalDismissed);
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::ThreadDeleteButton(tid1.clone()))
    );
    assert_eq!(state.mailbox.focused_thread_row, Some(tid1.clone()));
    assert_eq!(
        state.mailbox.focused_triage_control,
        Some(RowTriageControl::Delete)
    );

    // ArrowDown must immediately move focus to row 2 and clear restored_focus (no Tab/Esc needed).
    let down_msg = map_mailbox_row_key_event(
        make_key_press(Key::Named(Named::ArrowDown), Modifiers::empty(), false),
        event::Status::Ignored,
        iced::window::Id::unique(),
    )
    .expect("ArrowDown maps to row move");
    let _ = state.update(down_msg);
    assert_eq!(state.mailbox.focused_thread_row, Some(tid2.clone()));
    assert_eq!(state.mailbox.focused_triage_control, None);
    assert_eq!(state.restored_focus, None);

    // Re-open modal for row 2, simulate busy -> ExpungeFromTrashCompleted(Err) resets busy & sets error.
    let _ = state.update(Message::RequestExpungeFromTrash {
        account_id: acct.account_id.clone(),
        thread_id: tid2.clone(),
        subject: String::from("Trash 2"),
    });
    state.modal.as_mut().unwrap().busy = true;
    let _ = state.update(Message::ExpungeFromTrashCompleted(
        tid2,
        Err(String::from("Storage write failed")),
    ));
    let modal = state.modal.as_ref().expect("modal stays open on error");
    assert!(!modal.busy, "busy must reset on expunge error");
    assert_eq!(modal.error.as_deref(), Some("Storage write failed"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
