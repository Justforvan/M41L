//! Unit tests for `MailboxList` row hover/keyboard-focus parity, folder triage controls,
//! rapid sequential triage, and stale page invalidation.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::window;
use mail_core::domain::{
    StandardFolder, ThreadId, ThreadListPage, ThreadListRow, ThreadTriageAction, TriageOutcome,
};

use super::{boot_test_core, dummy_account};
use crate::app::mailbox_list::{
    RowTriageControl, map_mailbox_row_key_event, triage_controls_for_folder,
};
use crate::app::{ActiveSurface, AppState, Message};

#[test]
fn thread_row_hover_keyboard_focus_parity_and_folder_triage_controls() {
    // Folder-specific triage control visibility (zero dead buttons).
    assert_eq!(
        triage_controls_for_folder(StandardFolder::Inbox),
        &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Archive,
            RowTriageControl::Delete,
        ]
    );
    assert_eq!(
        triage_controls_for_folder(StandardFolder::Junk),
        &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::MarkNotJunk,
            RowTriageControl::Delete,
        ]
    );
    assert_eq!(
        triage_controls_for_folder(StandardFolder::Sent),
        &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Delete,
        ]
    );
    assert_eq!(
        triage_controls_for_folder(StandardFolder::Archive),
        &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Delete,
        ]
    );
    assert_eq!(
        triage_controls_for_folder(StandardFolder::Trash),
        &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Delete,
        ]
    );
    assert!(triage_controls_for_folder(StandardFolder::Drafts).is_empty());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-triage-ui", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;
    let tid1 = ThreadId::new_v7();
    let tid2 = ThreadId::new_v7();
    state.mailbox.page = ThreadListPage {
        total_count: 2,
        unread_count: 1,
        offset: 0,
        rows: vec![
            ThreadListRow {
                thread_id: tid1.clone(),
                account_id: acct_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Alice"),
                sender_address: String::from("alice@example.test"),
                subject: String::from("First"),
                snippet: String::from("Snippet 1"),
                latest_message_at: String::from("2026-12-01T10:00:00Z"),
                latest_message_at_ms: 2000,
                is_unread: true,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            },
            ThreadListRow {
                thread_id: tid2.clone(),
                account_id: acct_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Bob"),
                sender_address: String::from("bob@example.test"),
                subject: String::from("Second"),
                snippet: String::from("Snippet 2"),
                latest_message_at: String::from("2026-12-01T09:00:00Z"),
                latest_message_at_ms: 1000,
                is_unread: false,
                is_starred: true,
                has_attachments: true,
                message_count: 2,
            },
        ],
    };

    // Pointer hover reveals row triage strip; moving to row 2 ignores stale exit of row 1.
    let _ = state.update(Message::ThreadRowHovered(tid1.clone()));
    assert_eq!(state.mailbox.hovered_thread, Some(tid1.clone()));
    drop(state.view());
    let _ = state.update(Message::ThreadRowHovered(tid2.clone()));
    let _ = state.update(Message::ThreadRowHoverExited(tid1.clone()));
    assert_eq!(state.mailbox.hovered_thread, Some(tid2.clone()));
    let _ = state.update(Message::ThreadRowHoverExited(tid2.clone()));
    assert_eq!(state.mailbox.hovered_thread, None);

    // Keyboard ArrowDown focuses row 1, ArrowRight focuses ToggleRead, Enter marks it read optimistically.
    let down_ev = map_mailbox_row_key_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::ArrowDown),
            modified_key: Key::Named(Named::ArrowDown),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowDown),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(down_ev, Some(Message::MailboxFocusRowMove(1))));
    let _ = state.update(down_ev.unwrap());
    assert_eq!(state.mailbox.focused_thread_row, Some(tid1.clone()));
    assert_eq!(state.mailbox.focused_triage_control, None);
    drop(state.view());

    let _ = state.update(Message::MailboxFocusTriageMove(1));
    assert_eq!(
        state.mailbox.focused_triage_control,
        Some(RowTriageControl::ToggleRead)
    );
    drop(state.view());

    let _ = state.update(Message::MailboxActivateFocusedTriage);
    assert!(
        !state.mailbox.page.rows[0].is_unread,
        "optimistic SetRead(true)"
    );

    // FloatingMenu open blocks row hover and triage clicks.
    let _ = state.update(Message::ToggleFolderDropdown);
    assert!(state.mailbox.floating_menu.is_some());
    let _ = state.update(Message::ThreadRowHovered(tid1.clone()));
    assert_eq!(state.mailbox.hovered_thread, None);
    assert_eq!(
        state
            .update(Message::ThreadTriageRequested(
                acct_id.clone(),
                tid1.clone(),
                ThreadTriageAction::ArchiveThreadInboxOnly,
            ))
            .units(),
        0
    );
    assert_eq!(state.mailbox.page.rows.len(), 2);

    // Close FloatingMenu -> Archive optimistically removes row 1 from Inbox slice.
    let _ = state.update(Message::CloseFloatingMenu);
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id,
        tid1,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    ));
    assert_eq!(state.mailbox.page.rows.len(), 1);
    assert_eq!(state.mailbox.page.total_count, 1);

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn triage_completion_stale_page_invalidation_and_folder_mismatch_guards() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-triage-guards", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;
    state.mailbox.folder = StandardFolder::Archive;
    let tid = ThreadId::new_v7();
    let row = ThreadListRow {
        thread_id: tid.clone(),
        account_id: acct_id.clone(),
        account_display_name: String::from("Work"),
        sender_name: String::from("Alice"),
        sender_address: String::from("alice@example.test"),
        subject: String::from("Subj"),
        snippet: String::from("Snip"),
        latest_message_at: String::from("2026-12-01T10:00:00Z"),
        latest_message_at_ms: 2000,
        is_unread: true,
        is_starred: false,
        has_attachments: false,
        message_count: 1,
    };
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![row.clone()],
    };

    // Stale ArchiveThreadInboxOnly or MarkNotJunk in Archive must be ignored with 0 tasks and no mutation.
    assert_eq!(
        state
            .update(Message::ThreadTriageRequested(
                acct_id.clone(),
                tid.clone(),
                ThreadTriageAction::ArchiveThreadInboxOnly,
            ))
            .units(),
        0
    );
    assert_eq!(
        state
            .update(Message::ThreadTriageRequested(
                acct_id.clone(),
                tid.clone(),
                ThreadTriageAction::MarkNotJunk,
            ))
            .units(),
        0
    );
    assert_eq!(state.mailbox.page.rows.len(), 1);
    assert!(state.error_banner.is_none());

    // Optimistic mutation bumps page_seq so an in-flight ThreadPageLoaded cannot overwrite it.
    let inflight_seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id,
        tid,
        ThreadTriageAction::SetRead(true),
    ));
    assert!(!state.mailbox.page.rows[0].is_unread);
    assert!(state.mailbox.page_seq > inflight_seq);

    let _ = state.update(Message::ThreadPageLoaded(
        inflight_seq,
        Ok(ThreadListPage {
            total_count: 1,
            unread_count: 1,
            offset: 0,
            rows: vec![row],
        }),
    ));
    assert!(
        !state.mailbox.page.rows[0].is_unread,
        "stale ThreadPageLoaded must not revert optimistic SetRead"
    );

    // ThreadTriageCompleted(Ok) reloads without error banner; Err sets error banner and reloads.
    let seq_before_ok = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert!(state.error_banner.is_none());
    assert!(state.mailbox.page_seq > seq_before_ok);

    let seq_before_err = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadTriageCompleted(Err(String::from(
        "Storage write failed",
    ))));
    assert_eq!(state.error_banner.as_deref(), Some("Storage write failed"));
    assert!(state.mailbox.page_seq > seq_before_err);

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn rapid_sequential_triage_defers_reload_until_all_in_flight_finish_and_guards_surface() {
    let (root, _paths, _creds, core) =
        boot_test_core("mailbox-triage-inflight", Ok(()), Ok(())).await;
    let mut snap = core.snapshot().await.expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let tid_a = ThreadId::new_v7();
    let tid_b = ThreadId::new_v7();
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 2,
        unread_count: 1,
        offset: 0,
        rows: vec![
            ThreadListRow {
                thread_id: tid_a.clone(),
                account_id: acct_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Alice"),
                sender_address: String::from("alice@example.test"),
                subject: String::from("Thread A"),
                snippet: String::from("Snippet A"),
                latest_message_at: String::from("2026-12-01T10:00:00Z"),
                latest_message_at_ms: 2000,
                is_unread: true,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            },
            ThreadListRow {
                thread_id: tid_b.clone(),
                account_id: acct_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Bob"),
                sender_address: String::from("bob@example.test"),
                subject: String::from("Thread B"),
                snippet: String::from("Snippet B"),
                latest_message_at: String::from("2026-12-01T09:00:00Z"),
                latest_message_at_ms: 1000,
                is_unread: true,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            },
        ],
    };

    // Rapid sequential optimistic triage: two in-flight operations.
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id.clone(),
        tid_a.clone(),
        ThreadTriageAction::SetStarred(true),
    ));
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id.clone(),
        tid_b.clone(),
        ThreadTriageAction::SetStarred(true),
    ));
    assert_eq!(state.mailbox.in_flight_triage, 2);
    assert!(state.mailbox.page.rows[0].is_starred);
    assert!(state.mailbox.page.rows[1].is_starred);

    // First completion must NOT trigger a reload while the second triage is still in flight.
    let first_done = state.update(Message::ThreadTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert_eq!(state.mailbox.in_flight_triage, 1);
    assert_eq!(
        first_done.units(),
        0,
        "first completion must not reload pre-commit snapshot while second triage is in flight"
    );

    // Final completion triggers reload.
    let second_done = state.update(Message::ThreadTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert_eq!(state.mailbox.in_flight_triage, 0);
    assert!(
        second_done.units() > 0,
        "final completion must reload mailbox data"
    );

    // Non-MailboxList surface blocks queued triage and Trash expunge modal requests.
    state.surface = ActiveSurface::Preferences;
    state.mailbox.folder = StandardFolder::Trash;
    let blocked_expunge = state.update(Message::RequestExpungeFromTrash {
        account_id: acct_id.clone(),
        thread_id: tid_a.clone(),
        subject: String::from("Thread A"),
    });
    assert_eq!(blocked_expunge.units(), 0);
    assert!(state.modal.is_none());

    let blocked_triage = state.update(Message::ThreadTriageRequested(
        acct_id.clone(),
        tid_a,
        ThreadTriageAction::SetRead(true),
    ));
    assert_eq!(blocked_triage.units(), 0);
    assert_eq!(state.mailbox.in_flight_triage, 0);

    // Optimistic triage honors active Unread/Starred quick filters and updates unread_count.
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.folder = StandardFolder::Inbox;
    let tid_u1 = ThreadId::new_v7();
    let tid_u2 = ThreadId::new_v7();
    let tid_s1 = ThreadId::new_v7();
    let make_row =
        |tid: &ThreadId, subject: &str, is_unread: bool, is_starred: bool| ThreadListRow {
            thread_id: tid.clone(),
            account_id: acct_id.clone(),
            account_display_name: String::from("Work"),
            sender_name: String::from("Alice"),
            sender_address: String::from("alice@example.test"),
            subject: String::from(subject),
            snippet: String::from("Snippet"),
            latest_message_at: String::from("2026-12-01T10:00:00Z"),
            latest_message_at_ms: 2000,
            is_unread,
            is_starred,
            has_attachments: false,
            message_count: 1,
        };
    state.mailbox.unread_only = true;
    state.mailbox.page = ThreadListPage {
        total_count: 2,
        offset: 0,
        rows: vec![
            make_row(&tid_u1, "Unread 1", true, false),
            make_row(&tid_u2, "Unread 2", true, true),
        ],
        unread_count: 2,
    };
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id.clone(),
        tid_u1.clone(),
        ThreadTriageAction::SetRead(true),
    ));
    assert_eq!(state.mailbox.page.rows.len(), 1);
    assert_eq!(state.mailbox.page.rows[0].thread_id, tid_u2);
    assert_eq!(state.mailbox.page.total_count, 1);
    assert_eq!(state.mailbox.page.unread_count, 1);

    // Archiving an unread row decrements both total_count and unread_count.
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id.clone(),
        tid_u2,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    ));
    assert!(state.mailbox.page.rows.is_empty());
    assert_eq!(state.mailbox.page.total_count, 0);
    assert_eq!(state.mailbox.page.unread_count, 0);

    // Unstarring under starred_only removes the row and decrements unread_count if unread.
    state.mailbox.unread_only = false;
    state.mailbox.starred_only = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        offset: 0,
        rows: vec![make_row(&tid_s1, "Starred Unread", true, true)],
        unread_count: 1,
    };
    let _ = state.update(Message::ThreadTriageRequested(
        acct_id,
        tid_s1,
        ThreadTriageAction::SetStarred(false),
    ));
    assert!(state.mailbox.page.rows.is_empty());
    assert_eq!(state.mailbox.page.total_count, 0);
    assert_eq!(state.mailbox.page.unread_count, 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
