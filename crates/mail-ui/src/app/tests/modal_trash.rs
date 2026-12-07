//! Tests for Trash permanent-delete confirmation modal cancel, confirm, error, and arrow navigation.

use std::sync::Arc;

use iced::event;
use iced::keyboard::{Key, Modifiers, key::Named};
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AddAccountRequest, MailboxScope, ProviderKind, StandardFolder, ThreadId, ThreadListPage,
    ThreadListQuery, ThreadListRow, TlsMode, TriageOutcome,
};
use mail_core::store::SqliteStore;
use mail_core::sync::ingest::{RawImapMessage, parse_imap_message};

use super::modal::make_key_press;
use super::{boot_test_core, drive_output};
use crate::app::mailbox_list::{RowTriageControl, map_mailbox_row_key_event};
use crate::app::modal::{ConfirmationTone, FocusTarget, ModalFocus};
use crate::app::{AppState, Message};

#[tokio::test]
async fn trash_permanent_delete_modal_guards_sqlite_on_cancel_and_expunges_on_confirm() {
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
    assert!(
        !modal.body().contains('\u{2014}'),
        "no em dashes in modal copy"
    );
    assert_eq!(
        modal.body().matches('.').count(),
        1,
        "one terse safety sentence"
    );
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
    assert!(
        state.modal.is_none(),
        "modal closes after expunge completes"
    );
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
    assert_eq!(
        pending_expunge_count, 1,
        "durable expunge pending_op must exist"
    );

    store.shutdown().await.expect("shutdown store");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn trash_modal_cancel_allows_immediate_arrow_navigation_and_error_shows_modal_error() {
    let (root, _paths, _creds, core) = boot_test_core("modal-trash-nav-err", Ok(()), Ok(())).await;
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
