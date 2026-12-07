//! Unit tests for Story 3.1 `ActiveSurface::MessageView`: open/back scroll preservation,
//! optimistic mark-read on open, reading-view triage parity + Trash confirmation modal,
//! `CoreEvent::ThreadMerged` live remapping, and `HeadersOnly` online skeleton / offline retry states.

use std::sync::Arc;

use iced::Size;
use iced::Task;
use iced::event::{self, Event};
use iced::futures::{StreamExt, stream};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::widget::text_editor;
use iced::window;
use iced_runtime::futures::subscription;
use mail_core::domain::{
    AccountId, AppSnapshot, DraftId, DraftKind, DraftSummary, FetchedBodyDetail, LocalDraft,
    MailboxScope, MessageBodyState, MessageId, StandardFolder, ThreadDetail, ThreadId,
    ThreadListPage, ThreadListRow, ThreadMessageDetail, ThreadTriageAction, TriageOutcome,
};
use mail_core::service::{CoreEvent, RefreshSignal};
use mail_core::storage_paths::AppPaths;

use super::composer::state_with_account;
use super::{boot_test_core, drive_all_tasks, drive_output, dummy_account};
use crate::app::message_view::{
    BodyFetchError, MessageBodyFetchStatus, QuickReplyFocus, QuickReplyLeave, QuickReplyOrigin,
    map_quick_reply_key_event,
};
use crate::app::modal::ConfirmationAction;
use crate::app::{ActiveSurface, AppState, Message};

fn sample_row(acct_id: &AccountId, thread_id: &ThreadId, is_unread: bool) -> ThreadListRow {
    ThreadListRow {
        thread_id: thread_id.clone(),
        account_id: acct_id.clone(),
        account_display_name: String::from("Work"),
        sender_name: String::from("Alice"),
        sender_address: String::from("alice@example.test"),
        subject: String::from("Quarterly review"),
        snippet: String::from("Please check the deck"),
        latest_message_at: String::from("2026-12-01T10:00:00Z"),
        latest_message_at_ms: 2000,
        is_unread,
        is_starred: false,
        has_attachments: false,
        message_count: 2,
    }
}

pub(super) fn sample_detail(
    acct_id: &AccountId,
    thread_id: &ThreadId,
    msg_id: &MessageId,
    body_state: MessageBodyState,
    is_unread: bool,
) -> ThreadDetail {
    ThreadDetail {
        thread_id: thread_id.clone(),
        account_id: acct_id.clone(),
        account_display_name: String::from("Work"),
        subject: String::from("Quarterly review"),
        is_unread,
        is_starred: false,
        messages: vec![ThreadMessageDetail {
            message_id: msg_id.clone(),
            account_id: acct_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Alice"),
            from_address: String::from("alice@example.test"),
            to_addresses: vec![String::from("me@example.test")],
            cc_addresses: Vec::new(),
            subject: String::from("Quarterly review"),
            snippet: String::from("Please check the deck"),
            received_at: String::from("2026-12-01T10:00:00Z"),
            received_at_ms: 2000,
            is_unread,
            is_starred: false,
            has_attachments: false,
            body_state,
            body_plain: if body_state == MessageBodyState::Cached {
                String::from("Full plain text body.")
            } else {
                String::new()
            },
            raw_plain: (body_state == MessageBodyState::Cached)
                .then(|| String::from("Full plain text body.")),
            raw_html: None,
            attachments: Vec::new(),
        }],
    }
}

#[test]
fn open_thread_marks_read_and_back_restores_scroll_and_filters() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-open-back", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    state.mailbox.folder = StandardFolder::Inbox;
    state.mailbox.scope = MailboxScope::Account(acct_id.clone());
    state.mailbox.starred_only = true;
    state.mailbox.search_query = String::from("review");
    state.mailbox.scroll_offset_y = 640.0;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![sample_row(&acct_id, &tid, true)],
    };

    // Keyboard Enter on focused row (no triage button focused) opens MessageView.
    state.mailbox.focused_thread_row = Some(tid.clone());
    state.mailbox.focused_triage_control = None;
    let _ = state.update(Message::MailboxActivateFocusedTriage);

    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&tid));
    assert!(state.message_view.auto_marked_read);
    assert!(!state.mailbox.page.rows[0].is_unread);
    assert_eq!(state.mailbox.page.unread_count, 0);

    // Back restores MailboxList with exact folder, scope, filters/search, and scroll_offset_y.
    let _ = state.update(Message::BackFromMessageView);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.mailbox.folder, StandardFolder::Inbox);
    assert_eq!(state.mailbox.scope, MailboxScope::Account(acct_id));
    assert!(state.mailbox.starred_only);
    assert_eq!(state.mailbox.search_query, "review");
    assert!((state.mailbox.scroll_offset_y - 640.0).abs() < f32::EPSILON);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn reading_view_triage_parity_trash_modal_and_manual_mark_unread_no_re_read() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-triage", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![sample_row(&acct_id, &tid, true)],
    };

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });
    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        seq,
        Ok(Some(sample_detail(
            &acct_id,
            &tid,
            &mid,
            MessageBodyState::Cached,
            false,
        ))),
    ));

    // Manual Mark unread must keep unread without triggering auto-re-mark-read on reload.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::SetRead(false),
    ));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .expect("detail")
            .is_unread
    );
    assert!(state.message_view.auto_marked_read);

    // Reloading detail with is_unread = true must NOT flip it back to read.
    let seq2 = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        seq2,
        Ok(Some(sample_detail(
            &acct_id,
            &tid,
            &mid,
            MessageBodyState::Cached,
            true,
        ))),
    ));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .expect("detail")
            .is_unread
    );

    // Star toggles optimistically.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::SetStarred(true),
    ));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .expect("detail")
            .is_starred
    );

    // Archive exits to MailboxList and removes the row optimistically.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ArchiveThreadInboxOnly,
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.mailbox.page.rows.is_empty());

    // In Trash, Delete routes through ConfirmationModal (never deletes directly).
    state.mailbox.folder = StandardFolder::Trash;
    let trash_tid = ThreadId::new_v7();
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: trash_tid.clone(),
    });
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ExpungeFromTrash,
    ));
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(matches!(
        state.modal.as_ref().map(|m| &m.action),
        Some(ConfirmationAction::ExpungeFromTrash { thread_id, .. }) if thread_id == &trash_tid
    ));

    // Dismissing modal stays on MessageView.
    let _ = state.update(Message::ModalDismissed);
    assert!(state.modal.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);

    // Confirming expunge completion exits cleanly back to MailboxList.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::MoveToTrash,
    ));
    assert!(state.modal.is_some());
    let _ = state.update(Message::ExpungeFromTrashCompleted(
        trash_tid,
        Ok(TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }),
    ));
    assert!(state.modal.is_none());
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn thread_merged_while_reading_remaps_and_headers_only_offline_retry_flow() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-merge-fetch", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let merged_tid = ThreadId::new_v7();
    let surviving_tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: merged_tid.clone(),
    });
    // Render loading skeleton at narrow 640px width without panic.
    let _ = state.update(Message::WindowResized(Size::new(640.0, 480.0)));
    let _ = state.view();

    // ThreadMerged remaps active thread_id in place without closing MessageView.
    let _ = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: acct_id.clone(),
        surviving_thread_id: surviving_tid.clone(),
        merged_thread_ids: vec![merged_tid],
    }));
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&surviving_tid));

    // Loading a HeadersOnly message automatically enters Fetching state (quiet skeleton).
    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        seq,
        Ok(Some(sample_detail(
            &acct_id,
            &surviving_tid,
            &mid,
            MessageBodyState::HeadersOnly,
            false,
        ))),
    ));
    assert_eq!(
        state.message_view.body_statuses.get(&mid),
        Some(&MessageBodyFetchStatus::Fetching)
    );
    let _ = state.view();

    // Offline failure transitions to Offline status (`Offline · Reconnect to load` + Retry).
    let fetch_seq = state.message_view.body_fetch_seq;
    let _ = state.update(Message::BodyFetched(
        fetch_seq,
        mid.clone(),
        Err(BodyFetchError::Offline),
    ));
    assert_eq!(
        state.message_view.body_statuses.get(&mid),
        Some(&MessageBodyFetchStatus::Offline)
    );
    let _ = state.view();

    // Clicking Retry re-invokes fetch_body and transitions back to Fetching.
    let _ = state.update(Message::FetchMessageBody {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
    });
    assert_eq!(
        state.message_view.body_statuses.get(&mid),
        Some(&MessageBodyFetchStatus::Fetching)
    );

    // Successful fetch updates message in place to Cached.
    let _ = state.update(Message::BodyFetched(
        fetch_seq,
        mid.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Loaded >90d body"),
            raw_plain: Some(String::from("Loaded >90d body")),
            raw_html: None,
            snippet: String::from("Loaded >90d body"),
            has_attachments: false,
            attachments: Vec::new(),
        }),
    ));
    assert!(!state.message_view.body_statuses.contains_key(&mid));
    let msg = &state.message_view.detail.as_ref().expect("detail").messages[0];
    assert_eq!(msg.body_state, MessageBodyState::Cached);
    assert_eq!(msg.body_plain, "Loaded >90d body");
    let _ = state.view();

    // Missing thread returns cleanly to MailboxList.
    let missing_seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(missing_seq, Ok(None)));
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn message_view_handles_snapshot_loaded_account_removed_refresh_and_merge_modal() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-events", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct1 = dummy_account();
    let acct2 = dummy_account();
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();
    snap.accounts = vec![acct1.clone(), acct2.clone()];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap.clone());
    let tid = ThreadId::new_v7();
    let merged_tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    // Open thread on acct1.
    let _ = state.update(Message::OpenThread {
        account_id: acct1_id.clone(),
        thread_id: tid.clone(),
    });
    let seq_before_refresh = state.message_view.detail_seq;

    // RefreshSignal::MailboxUpdated for acct1 bumps detail_seq (triggers reload).
    let _ = state.update(Message::CoreRefresh(RefreshSignal::MailboxUpdated(
        acct1_id.clone(),
    )));
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.detail_seq, seq_before_refresh + 1);

    // CoreEvent::ThreadMerged matching surviving_thread_id also reloads detail and dismisses
    // any Trash confirmation modal targeting a merged thread.
    state.mailbox.folder = StandardFolder::Trash;
    state.message_view.folder = StandardFolder::Trash;
    let _ = state.update(Message::RequestExpungeFromTrash {
        account_id: acct1_id.clone(),
        thread_id: merged_tid.clone(),
        subject: String::from("Merged"),
    });
    assert!(state.modal.is_some());
    // While modal is open, FetchMessageBody is ignored.
    let _ = state.update(Message::FetchMessageBody {
        account_id: acct1_id.clone(),
        message_id: mid.clone(),
    });
    assert!(!state.message_view.body_statuses.contains_key(&mid));

    let seq_before_merge = state.message_view.detail_seq;
    let _ = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: acct1_id.clone(),
        surviving_thread_id: tid.clone(),
        merged_thread_ids: vec![merged_tid],
    }));
    assert!(state.modal.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.detail_seq, seq_before_merge + 1);

    // SnapshotLoaded (2 -> 1) removing acct1 exits MessageView to MailboxList and clears state.
    let snap_only_acct2 = AppSnapshot {
        settings: snap.settings.clone(),
        accounts: vec![acct2.clone()],
        outbox_items: Vec::new(),
    };
    let snap_seq = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(snap_only_acct2)));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.message_view.thread_id.is_none());

    // Open thread on acct2, then SnapshotLoaded (1 -> 0) exits to Onboarding and clears message_view.
    let tid2 = ThreadId::new_v7();
    let _ = state.update(Message::OpenThread {
        account_id: acct2_id.clone(),
        thread_id: tid2.clone(),
    });
    assert_eq!(state.surface, ActiveSurface::MessageView);
    let snap_empty = AppSnapshot {
        settings: snap.settings.clone(),
        accounts: Vec::new(),
        outbox_items: Vec::new(),
    };
    let snap_seq2 = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq2, Ok(snap_empty)));
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert!(state.message_view.thread_id.is_none());

    // CoreEvent::AccountRemoved while viewing a thread on that account exits cleanly (2 -> 1).
    state.snapshot.accounts = vec![acct1, acct2];
    state.surface = ActiveSurface::MailboxList;
    let _ = state.update(Message::OpenThread {
        account_id: acct1_id.clone(),
        thread_id: tid,
    });
    assert_eq!(state.surface, ActiveSurface::MessageView);
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct1_id)));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.message_view.thread_id.is_none());

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn message_view_triage_completion_open_unread_branches_non_disposal_scope_and_fetch_dedup() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-edge-cases", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    let mid_inbox = MessageId::new_v7();
    let mid_sent = MessageId::new_v7();

    // 1. Pre-commit race: open unread thread (auto_marked_read = true, in_flight_triage = 1),
    //    then ThreadDetailLoaded arrives with stale is_unread = true on both Inbox and Sent.
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![sample_row(&acct_id, &tid, true)],
    };
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });
    assert_eq!(state.message_view.in_flight_triage, 1);

    let mut two_msg_detail =
        sample_detail(&acct_id, &tid, &mid_inbox, MessageBodyState::Cached, true);
    two_msg_detail.messages.push(ThreadMessageDetail {
        message_id: mid_sent.clone(),
        account_id: acct_id.clone(),
        standard_folder: StandardFolder::Sent,
        from_name: String::from("Me"),
        from_address: String::from("me@example.test"),
        to_addresses: vec![String::from("alice@example.test")],
        cc_addresses: Vec::new(),
        subject: String::from("Project update"),
        snippet: String::from("Reply"),
        received_at: String::from("2026-12-05T10:05:00Z"),
        received_at_ms: 2_000,
        is_unread: true,
        is_starred: true,
        has_attachments: false,
        body_state: MessageBodyState::Cached,
        body_plain: String::from("Inline sent reply"),
        raw_plain: Some(String::from("Inline sent reply")),
        raw_html: None,
        attachments: Vec::new(),
    });
    two_msg_detail.is_starred = true;

    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(two_msg_detail))));
    let detail = state.message_view.detail.as_ref().expect("detail");
    assert!(
        !detail.is_unread,
        "pre-commit race must keep non-disposal messages read"
    );
    assert!(detail.messages.iter().all(|m| !m.is_unread));

    // 2. Non-disposal SetStarred(false) must also clear starred state on inline Sent messages.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::SetStarred(false),
    ));
    assert_eq!(state.message_view.in_flight_triage, 2);
    let detail = state.message_view.detail.as_ref().expect("detail");
    assert!(!detail.is_starred);
    assert!(detail.messages.iter().all(|m| !m.is_starred));

    // 3. ReadingViewTriageCompleted batching: first Ok decrements 2 -> 1 without reloading.
    let detail_seq_before = state.message_view.detail_seq;
    let page_seq_before = state.mailbox.page_seq;
    let _ = state.update(Message::ReadingViewTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert_eq!(state.message_view.in_flight_triage, 1);
    assert_eq!(state.message_view.detail_seq, detail_seq_before);
    assert_eq!(state.mailbox.page_seq, page_seq_before);

    // 4. Archive while 1 triage is still in flight keeps in_flight_triage monotonic (1 -> 2),
    //    so earlier completion (2 -> 1) does NOT prematurely reload before Archive commits (1 -> 0).
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ArchiveThreadInboxOnly,
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.message_view.in_flight_triage, 2);

    let page_seq_after_archive = state.mailbox.page_seq;
    let _ = state.update(Message::ReadingViewTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert_eq!(state.message_view.in_flight_triage, 1);
    assert_eq!(state.mailbox.page_seq, page_seq_after_archive);

    // Final Ok triggers mailbox-only reload on MailboxList.
    let _ = state.update(Message::ReadingViewTriageCompleted(Ok(TriageOutcome {
        affected_messages: 1,
        enqueued_ops: 1,
    })));
    assert_eq!(state.message_view.in_flight_triage, 0);
    assert_eq!(state.mailbox.page_seq, page_seq_after_archive + 1);

    // 5. Late unread discovery (!auto_marked_read) when row wasn't marked unread in mailbox page.
    let tid2 = ThreadId::new_v7();
    let mid2 = MessageId::new_v7();
    state.mailbox.page.rows.clear();
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid2.clone(),
    });
    assert!(!state.message_view.auto_marked_read);
    assert_eq!(state.message_view.in_flight_triage, 0);

    let seq2 = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        seq2,
        Ok(Some(sample_detail(
            &acct_id,
            &tid2,
            &mid2,
            MessageBodyState::HeadersOnly,
            true,
        ))),
    ));
    assert!(state.message_view.auto_marked_read);
    assert_eq!(state.message_view.in_flight_triage, 1);
    assert!(
        !state
            .message_view
            .detail
            .as_ref()
            .expect("detail")
            .is_unread
    );

    // 6. FetchMessageBody while already Fetching is deduplicated (no-op).
    assert_eq!(
        state.message_view.body_statuses.get(&mid2),
        Some(&MessageBodyFetchStatus::Fetching)
    );
    let dedup_task = state.update(Message::FetchMessageBody {
        account_id: acct_id.clone(),
        message_id: mid2.clone(),
    });
    assert_eq!(dedup_task.units(), 0);

    // 7. ReadingViewTriageCompleted(Err) populates error_banner and reconciles detail + mailbox.
    let detail_seq_err = state.message_view.detail_seq;
    let page_seq_err = state.mailbox.page_seq;
    let _ = state.update(Message::ReadingViewTriageCompleted(Err(String::from(
        "Database unavailable",
    ))));
    assert_eq!(state.message_view.in_flight_triage, 0);
    assert_eq!(state.error_banner.as_deref(), Some("Database unavailable"));
    assert_eq!(state.message_view.detail_seq, detail_seq_err + 1);
    assert_eq!(state.mailbox.page_seq, page_seq_err + 1);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[allow(clippy::too_many_arguments)]
fn seed_thread_message(
    paths: &AppPaths,
    account_id: &AccountId,
    thread_id: &ThreadId,
    message_id: &MessageId,
    folder: &str,
    subject: &str,
    from_address: &str,
    #[allow(clippy::too_many_arguments)] is_unread: bool,
) {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.execute(
        "INSERT INTO threads (
            thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, ?3, '', '2026-12-01T00:00:00Z', 1000, ?4, 0, 1, 1000, 1000)",
        rusqlite::params![
            thread_id.as_str(),
            account_id.as_str(),
            subject,
            i64::from(is_unread),
        ],
    )
    .expect("insert thread");
    let uid: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages",
            [],
            |row| row.get(0),
        )
        .expect("next uid");
    conn.execute(
        "INSERT INTO messages (
            message_id, account_id, thread_id, standard_folder,
            remote_folder_name, uidvalidity, uid,
            rfc_message_id, in_reply_to, references_json,
            from_name, from_address, to_json, cc_json,
            delivered_to, reply_to, subject, snippet,
            received_at, received_at_ms, size_bytes,
            is_unread, is_starred, has_attachments, body_state,
            created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4,
            'INBOX', 1, ?9,
            ?5, NULL, '[\"root@example.com\"]',
            'Alice', ?6, '[\"me@example.com\"]', '[]',
            'me@example.com', NULL, ?7, '',
            '2026-12-01T00:00:00Z', 1000, 128,
            ?8, 0, 0, 'Cached',
            1000, 1000
         )",
        rusqlite::params![
            message_id.as_str(),
            account_id.as_str(),
            thread_id.as_str(),
            folder,
            format!("<{}@example.com>", message_id.as_str()),
            from_address,
            subject,
            i64::from(is_unread),
            uid,
        ],
    )
    .expect("insert message");
    conn.execute(
        "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
         VALUES (?1, NULL, 'Message body.', 1000)",
        rusqlite::params![message_id.as_str()],
    )
    .expect("insert body");
}

pub(super) async fn open_thread_with_quick_reply(
    state: &mut AppState,
    account_id: &AccountId,
    thread_id: &ThreadId,
) {
    let mut task = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: thread_id.clone(),
    });
    for _ in 0..4 {
        if task.units() == 0 {
            break;
        }
        let messages = drive_all_tasks(task).await;
        task = Task::none();
        for msg in messages {
            let next = state.update(msg);
            if state.message_view.quick_reply.draft.is_some() {
                return;
            }
            if next.units() > 0 && task.units() == 0 {
                // Only follow one continuation (the thread detail); cancellation of
                // the rest is intentional in this test harness.
                task = next;
            }
        }
    }
}

fn count_drafts(paths: &AppPaths) -> i64 {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| row.get(0))
        .expect("count drafts")
}

fn draft_body(paths: &AppPaths, draft_id: &DraftId) -> Option<String> {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.query_row(
        "SELECT body_text FROM local_drafts WHERE draft_id = ?1",
        rusqlite::params![draft_id.as_str()],
        |row| row.get(0),
    )
    .ok()
}

fn insert_draft_row(
    paths: &AppPaths,
    account_id: &AccountId,
    draft_id: &DraftId,
    thread_id: Option<&ThreadId>,
    draft_kind: DraftKind,
    subject: &str,
    body: &str,
) {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.execute(
        "INSERT INTO local_drafts (
            draft_id, account_id, thread_id, draft_kind, subject, body_text,
            updated_at, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '2026-12-01T00:00:00Z', 1000)",
        rusqlite::params![
            draft_id.as_str(),
            account_id.as_str(),
            thread_id.map(ThreadId::as_str),
            draft_kind.as_db_str(),
            subject,
            body,
        ],
    )
    .expect("insert draft");
}

fn draft_summary(
    account_id: &AccountId,
    draft_id: DraftId,
    thread_id: Option<ThreadId>,
    thread_folder: Option<StandardFolder>,
    draft_kind: DraftKind,
    subject: &str,
) -> DraftSummary {
    DraftSummary {
        draft_id,
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        thread_id,
        thread_folder,
        draft_kind,
        subject: subject.to_owned(),
        to_addrs: vec![String::from("alice@example.com")],
        has_attachments: false,
        updated_at: String::from("2026-12-01T00:00:00Z"),
        updated_at_ms: 1000,
    }
}

#[tokio::test]
async fn quick_reply_dock_autosaves_back_flushes_and_never_touches_a_composer_draft() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-save").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Quick subject",
        "alice@example.com",
        false,
    );

    let composer_id = DraftId::new_v7();
    core.create_draft(
        composer_id.clone(),
        Some(account_id.clone()),
        mail_core::domain::DraftPrefill::Reply {
            thread_id: thread_id.clone(),
            source_message_id: Some(message_id),
        },
    )
    .await
    .expect("composer draft");
    let composer_before = core
        .load_draft(&composer_id)
        .await
        .expect("load composer")
        .expect("composer");

    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(state.surface, ActiveSurface::MessageView);
    let quick = &state.message_view.quick_reply;
    assert!(!quick.preparing);
    assert_eq!(quick.origin, QuickReplyOrigin::New);
    let draft = quick.draft.as_ref().expect("quick reply loaded");
    assert_eq!(draft.draft_kind, DraftKind::QuickReply);
    assert_eq!(draft.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(draft.subject, "Re: Quick subject");
    assert_eq!(draft.to_addrs, vec!["alice@example.com"]);
    assert_eq!(draft.body_text, "");
    assert_ne!(draft.draft_id, composer_id);
    let quick_id = draft.draft_id.clone();
    let _ = state.view();

    let edit_task = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('H'),
    )));
    assert!(
        edit_task.units() > 0,
        "typing must schedule a debounced save"
    );
    assert!(state.message_view.quick_reply.dirty);
    assert!(state.message_view.quick_reply.user_edited);

    let seq = state.message_view.quick_reply.save_seq;
    let stale = state.update(Message::QuickReplyAutoSaveDue(quick_id.clone(), seq - 1));
    assert_eq!(stale.units(), 0, "stale save timer must be ignored");
    let save_task = state.update(Message::QuickReplyAutoSaveDue(quick_id.clone(), seq));
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);
    let quick = &state.message_view.quick_reply;
    assert!(!quick.dirty);
    assert_eq!(
        quick.save_status,
        crate::app::composer::ComposerSaveStatus::Saved
    );
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("H"));

    let composer_after = core
        .load_draft(&composer_id)
        .await
        .expect("load composer")
        .expect("composer survives");
    assert_eq!(composer_after.body_text, composer_before.body_text);
    assert_eq!(composer_after.subject, composer_before.subject);
    assert_eq!(composer_after.draft_kind, DraftKind::Composer);
    assert_eq!(count_drafts(&paths), 2);

    // Back with a fresh edit saves first, then leaves.
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('i'),
    )));
    let back_task = state.update(Message::BackFromMessageView);
    assert_eq!(
        state.surface,
        ActiveSurface::MessageView,
        "Back must wait for the flush"
    );
    let saved = drive_output(back_task).await;
    let _ = state.update(saved);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("Hi"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_expand_promotes_the_same_draft_with_all_fields() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-expand").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Expand subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('X'),
    )));

    let expand_task = state.update(Message::QuickReplyExpand);
    let saved = drive_output(expand_task).await;
    let promote_task = state.update(saved);
    assert!(state.message_view.quick_reply.promoting);
    let promoted = drive_output(promote_task).await;
    let load_task = state.update(promoted);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    let composer = state.composer.as_ref().expect("composer");
    assert!(!composer.preparing);
    assert_eq!(composer.draft_id, quick_id);
    assert_eq!(composer.body.text(), "X");
    assert_eq!(composer.subject, "Re: Expand subject");
    assert_eq!(composer.to_text, "alice@example.com");
    assert_eq!(composer.return_to, ActiveSurface::MessageView);

    let promoted_draft = core
        .load_draft(&quick_id)
        .await
        .expect("load promoted")
        .expect("promoted draft");
    assert_eq!(promoted_draft.draft_kind, DraftKind::Composer);
    let expected_in_reply_to = format!("{}@example.com", message_id.as_str());
    assert_eq!(
        promoted_draft.in_reply_to.as_deref(),
        Some(expected_in_reply_to.as_str())
    );
    assert!(
        promoted_draft
            .references_header
            .as_deref()
            .is_some_and(|refs| refs.contains("root@example.com"))
    );
    assert_eq!(promoted_draft.thread_id.as_ref(), Some(&thread_id));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn drafts_quick_reply_row_opens_without_mark_read_and_focuses_the_dock() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-drafts").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Drafts subject",
        "alice@example.com",
        true,
    );
    let quick = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply");
    let quick_id = quick.draft_id.clone();
    core.save_draft(mail_core::domain::SaveDraftRequest {
        draft_id: quick_id.clone(),
        account_id: account_id.clone(),
        sender_identity_id: quick.sender_identity_id.clone(),
        to_addrs: quick.to_addrs.clone(),
        cc_addrs: quick.cc_addrs.clone(),
        bcc_addrs: quick.bcc_addrs.clone(),
        subject: quick.subject.clone(),
        body_text: String::from("D"),
    })
    .await
    .expect("save quick reply");

    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![DraftSummary {
        draft_id: quick_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        thread_id: Some(thread_id.clone()),
        thread_folder: Some(StandardFolder::Inbox),
        draft_kind: DraftKind::QuickReply,
        subject: String::from("Re: Drafts subject"),
        to_addrs: vec![String::from("alice@example.com")],
        has_attachments: false,
        updated_at: String::from("2026-12-01T00:00:00Z"),
        updated_at_ms: 1000,
    }];
    let task = state.update(Message::ActivateDraft(quick_id.clone()));
    let detail = drive_output(task).await;
    let task = state.update(detail);
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);

    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.folder, StandardFolder::Inbox);
    assert!(state.message_view.suppress_auto_mark_read);
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body)
    );
    assert_eq!(
        state
            .message_view
            .quick_reply
            .draft
            .as_ref()
            .map(|d| d.body_text.clone()),
        Some(String::from("D"))
    );
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| detail.is_unread),
        "QuickReply recovery must not mark the thread read"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_with_a_missing_thread_promotes_and_opens_in_the_composer() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-orphan").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let draft_id = DraftId::new_v7();
    {
        let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO local_drafts (
                draft_id, account_id, thread_id, draft_kind, subject, body_text,
                updated_at, updated_at_ms
             ) VALUES (?1, ?2, NULL, 'QuickReply', 'Re: Orphan', 'Orphan body',
                       '2026-12-01T00:00:00Z', 1000)",
            rusqlite::params![draft_id.as_str(), account_id.as_str()],
        )
        .expect("insert orphan quick reply");
    }
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![DraftSummary {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        thread_id: None,
        thread_folder: None,
        draft_kind: DraftKind::QuickReply,
        subject: String::from("Re: Orphan"),
        to_addrs: vec![String::from("alice@example.com")],
        has_attachments: false,
        updated_at: String::from("2026-12-01T00:00:00Z"),
        updated_at_ms: 1000,
    }];
    state.mailbox.focused_draft_row = Some(draft_id.clone());
    let promote_task = state.update(Message::MailboxActivateFocusedTriage);
    let promoted = drive_output(promote_task).await;
    let load_task = state.update(promoted);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    let composer = state.composer.as_ref().expect("composer");
    assert!(!composer.preparing);
    assert_eq!(composer.draft_id, draft_id);
    assert_eq!(composer.body.text(), "Orphan body");
    assert_eq!(composer.subject, "Re: Orphan");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_discards_an_unedited_row_on_leave_and_flushes_on_close() {
    // Unedited auto-created QuickReply leaves no row after Back.
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-discard").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Discard subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(count_drafts(&paths), 1);
    let back_task = state.update(Message::BackFromMessageView);
    let discarded = drive_output(back_task).await;
    let _ = state.update(discarded);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(
        count_drafts(&paths),
        0,
        "unedited QuickReply must be discarded"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);

    // Dirty QuickReply is flushed before CoreHandle::shutdown.
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-close").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Close subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('C'),
    )));
    let win = window::Id::unique();
    let close_task = state.update(Message::CloseRequested(win));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("C"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;
}

#[tokio::test]
async fn quick_reply_requires_a_received_source_and_stays_keyboard_reachable() {
    // Sent-only thread: no dock and no row.
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-sent-only").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "sent",
        "Sent only",
        "me@example.com",
        false,
    );
    let task = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: thread_id.clone(),
    });
    let detail = drive_output(task).await;
    let _ = state.update(detail);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(count_drafts(&paths), 0);
    let _ = state.view();
    let _ = state.update(Message::BackFromMessageView);

    // Trash-only thread: visible in Trash scope, but never a QuickReply source.
    state.mailbox.folder = StandardFolder::Trash;
    let trash_thread = ThreadId::new_v7();
    let trash_message = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &trash_thread,
        &trash_message,
        "trash",
        "Trash only",
        "alice@example.com",
        false,
    );
    let task = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: trash_thread,
    });
    let detail = drive_output(task).await;
    let _ = state.update(detail);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.messages.is_empty())
    );
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(count_drafts(&paths), 0);
    let _ = state.update(Message::BackFromMessageView);

    let press = |key: Key| {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::default(),
            text: None,
            repeat: false,
        });
        map_quick_reply_key_event(event, event::Status::Ignored, window::Id::unique())
            .expect("quick reply key event must map")
    };
    assert!(matches!(
        press(Key::Named(Named::Tab)),
        Message::QuickReplyFocusMove(1)
    ));
    assert!(matches!(
        press(Key::Named(Named::Enter)),
        Message::QuickReplyActivateFocus
    ));
    assert!(matches!(
        press(Key::Named(Named::Escape)),
        Message::QuickReplyClearFocus
    ));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_focus_and_merge_reload_keep_the_docked_edit() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-merge").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Merge subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();

    let _ = state.update(Message::QuickReplyFocusMove(1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body)
    );
    let _ = state.update(Message::QuickReplyFocusMove(1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Expand)
    );
    let _ = state.update(Message::QuickReplyFocusMove(-1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body)
    );
    let _ = state.update(Message::QuickReplyClearFocus);
    assert_eq!(state.message_view.quick_reply.focus, None);

    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('M'),
    )));
    let surviving = ThreadId::new_v7();
    let merge_task = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: account_id.clone(),
        surviving_thread_id: surviving.clone(),
        merged_thread_ids: vec![thread_id.clone()],
    }));
    assert!(
        merge_task.units() >= 2,
        "merge must batch reloads with the deferred flush"
    );
    let merge_messages = drive_all_tasks(merge_task).await;
    let saved = merge_messages
        .into_iter()
        .find(|msg| matches!(msg, Message::QuickReplySaved(..)))
        .expect("deferred QuickReply save");
    let _ = state.update(saved);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&surviving));
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("M"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_with_a_deleted_thread_promotes_after_the_detail_load() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-deleted-thread").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let draft_id = DraftId::new_v7();
    let deleted_thread = ThreadId::new_v7();
    {
        let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'Deleted', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 0, 1000, 1000)",
            rusqlite::params![deleted_thread.as_str(), account_id.as_str()],
        )
        .expect("insert thread");
        conn.execute(
            "INSERT INTO local_drafts (
                draft_id, account_id, thread_id, draft_kind, subject, body_text,
                updated_at, updated_at_ms
             ) VALUES (?1, ?2, ?3, 'QuickReply', 'Re: Deleted', 'Lost thread body',
                       '2026-12-01T00:00:00Z', 1000)",
            rusqlite::params![
                draft_id.as_str(),
                account_id.as_str(),
                deleted_thread.as_str(),
            ],
        )
        .expect("insert quick reply");
        conn.execute(
            "DELETE FROM threads WHERE thread_id = ?1",
            rusqlite::params![deleted_thread.as_str()],
        )
        .expect("delete thread");
    }
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![DraftSummary {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        thread_id: Some(deleted_thread),
        thread_folder: Some(StandardFolder::Inbox),
        draft_kind: DraftKind::QuickReply,
        subject: String::from("Re: Deleted"),
        to_addrs: vec![String::from("alice@example.com")],
        has_attachments: false,
        updated_at: String::from("2026-12-01T00:00:00Z"),
        updated_at_ms: 1000,
    }];
    state.mailbox.focused_draft_row = Some(draft_id.clone());
    let detail_task = state.update(Message::MailboxActivateFocusedTriage);
    let detail = drive_output(detail_task).await;
    let promote_task = state.update(detail);
    let promoted = drive_output(promote_task).await;
    let load_task = state.update(promoted);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.draft_id, draft_id);
    assert_eq!(composer.body.text(), "Lost thread body");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn close_flushes_the_dirty_dock_even_when_the_composer_is_open() {
    let (_root, paths, _core, mut state) =
        state_with_account("ui-quick-reply-close-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Close both",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('K'),
    )));

    let create_task = state.update(Message::ReplyFromMessageView);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert!(
        state
            .composer
            .as_ref()
            .is_some_and(|composer| !composer.user_edited)
    );

    let close_task = state.update(Message::CloseRequested(window::Id::unique()));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("K"));
    assert_eq!(
        count_drafts(&paths),
        1,
        "the unedited Composer is discarded"
    );
}

#[tokio::test]
async fn quick_reply_flushes_before_a_thread_switch_and_a_triage_exit() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-leave").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_a = ThreadId::new_v7();
    let message_a = MessageId::new_v7();
    let thread_b = ThreadId::new_v7();
    let message_b = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_a,
        &message_a,
        "inbox",
        "First thread",
        "alice@example.com",
        false,
    );
    seed_thread_message(
        &paths,
        &account_id,
        &thread_b,
        &message_b,
        "inbox",
        "Second thread",
        "bob@example.com",
        false,
    );

    open_thread_with_quick_reply(&mut state, &account_id, &thread_a).await;
    let quick_a = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('S'),
    )));
    let switch_task = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: thread_b.clone(),
    });
    assert_eq!(
        state.message_view.thread_id.as_ref(),
        Some(&thread_a),
        "the switch must wait for the dock save"
    );
    let saved = drive_output(switch_task).await;
    let _ = state.update(saved);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_b));
    assert_eq!(draft_body(&paths, &quick_a).as_deref(), Some("S"));

    // Open B's detail and dock, then archive with a fresh edit.
    let detail = drive_output(state.reload_thread_detail_task()).await;
    let task = state.update(detail);
    let created = drive_output(task).await;
    let _ = state.update(created);
    let quick_b = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("second quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('T'),
    )));
    let archive_task = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ArchiveThreadInboxOnly,
    ));
    let saved = drive_output(archive_task).await;
    let _ = state.update(saved);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(draft_body(&paths, &quick_b).as_deref(), Some("T"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_preparing_dock_renders_quiet_opening_state() {
    let (root, _paths, core, mut state) = state_with_account("ui-quick-reply-preparing").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id.clone());
    state.message_view.folder = StandardFolder::Inbox;
    state.message_view.detail = Some(sample_detail(
        &account_id,
        &thread_id,
        &message_id,
        MessageBodyState::Cached,
        false,
    ));
    state.message_view.quick_reply.preparing = true;
    assert!(state.message_view.quick_reply.draft.is_none());

    let _ = state.view();
    assert!(state.message_view.quick_reply.preparing);
    assert!(state.message_view.quick_reply.draft.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn triage_modal_exit_discards_an_unedited_new_quick_reply() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-modal-exit").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Trash subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(count_drafts(&paths), 1);
    state.message_view.folder = StandardFolder::Trash;

    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ExpungeFromTrash,
    ));
    assert!(state.modal.is_some(), "Expunge must open the confirmation");

    let exit_task = state.update(Message::ExpungeFromTrashCompleted(
        thread_id,
        Ok(TriageOutcome::default()),
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    let _ = drive_all_tasks(exit_task).await;
    assert_eq!(
        count_drafts(&paths),
        0,
        "an unedited QuickReply must be discarded on modal-driven exit"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn late_quick_reply_create_keeps_live_rows_and_resets_after_composer() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-late-create").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Late create",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let saved = core
        .load_draft(&quick_id)
        .await
        .expect("load quick reply")
        .expect("quick reply");

    let stale = state.message_view.quick_reply.seq.wrapping_sub(1);
    let task = state.update(Message::QuickReplyDraftCreated(
        stale,
        quick_id.clone(),
        Ok(saved.clone()),
    ));
    let _ = drive_all_tasks(task).await;
    assert_eq!(
        count_drafts(&paths),
        1,
        "a stale result the live dock owns must not be discarded"
    );

    state.surface = ActiveSurface::Composer;
    state.message_view.quick_reply.preparing = true;
    let minted = DraftId::new_v7();
    state.message_view.quick_reply.pending_draft_id = Some(minted.clone());
    let seq = state.message_view.quick_reply.seq;
    let task = state.update(Message::QuickReplyDraftCreated(
        seq,
        minted,
        Ok(saved.clone()),
    ));
    let _ = drive_all_tasks(task).await;
    assert!(!state.message_view.quick_reply.preparing);
    assert!(state.message_view.quick_reply.pending_draft_id.is_none());
    assert_eq!(count_drafts(&paths), 1);

    state.surface = ActiveSurface::MessageView;
    state.shutting_down = true;
    let task = state.update(Message::QuickReplyDraftCreated(
        seq,
        quick_id.clone(),
        Ok(saved),
    ));
    let _ = drive_all_tasks(task).await;
    assert_eq!(
        count_drafts(&paths),
        0,
        "shutdown must sweep the minted unedited row"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn late_quick_reply_create_is_swept_when_the_dock_no_longer_owns_it() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-late-sweep").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Late sweep",
        "alice@example.com",
        false,
    );
    let minted = DraftId::new_v7();
    insert_draft_row(
        &paths,
        &account_id,
        &minted,
        Some(&thread_id),
        DraftKind::QuickReply,
        "Re: Late sweep",
        "Sweep me",
    );
    let loaded = core
        .load_draft(&minted)
        .await
        .expect("load sweep row")
        .expect("sweep row");
    state.surface = ActiveSurface::MessageView;
    state.message_view.thread_id = Some(thread_id.clone());
    state.shutting_down = true;
    let seq = state.message_view.quick_reply.seq;
    let task = state.update(Message::QuickReplyDraftCreated(seq, minted, Ok(loaded)));
    let _ = drive_all_tasks(task).await;
    assert_eq!(
        count_drafts(&paths),
        0,
        "shutdown must sweep a minted row even when the thread matches"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn draft_row_loading_a_composer_draft_opens_the_composer() {
    let (root, paths, core, mut state) =
        state_with_account("ui-quick-reply-composer-mismatch").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Composer mismatch",
        "alice@example.com",
        false,
    );
    let composer = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            mail_core::domain::DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: Some(message_id),
            },
        )
        .await
        .expect("composer draft");
    let composer_id = composer.draft_id.clone();
    core.save_draft(mail_core::domain::SaveDraftRequest {
        draft_id: composer_id.clone(),
        account_id: account_id.clone(),
        sender_identity_id: composer.sender_identity_id.clone(),
        to_addrs: composer.to_addrs.clone(),
        cc_addrs: composer.cc_addrs.clone(),
        bcc_addrs: composer.bcc_addrs.clone(),
        subject: composer.subject.clone(),
        body_text: String::from("Composer body"),
    })
    .await
    .expect("save composer");

    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        composer_id.clone(),
        Some(thread_id),
        Some(StandardFolder::Inbox),
        DraftKind::QuickReply,
        "Re: Composer mismatch",
    )];
    let task = state.update(Message::ActivateDraft(composer_id.clone()));
    let detail = drive_output(task).await;
    let task = state.update(detail);
    let loaded = drive_output(task).await;
    let task = state.update(loaded);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);

    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.draft_id, composer_id);
    assert_eq!(composer.body.text(), "Composer body");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn disposal_only_thread_quick_reply_opens_in_trash_scope() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-disposal-only").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "trash",
        "Trash only",
        "alice@example.com",
        false,
    );
    let draft_id = DraftId::new_v7();
    insert_draft_row(
        &paths,
        &account_id,
        &draft_id,
        Some(&thread_id),
        DraftKind::QuickReply,
        "Re: Trash only",
        "Trash body",
    );
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        draft_id.clone(),
        Some(thread_id.clone()),
        Some(StandardFolder::Trash),
        DraftKind::QuickReply,
        "Re: Trash only",
    )];
    let task = state.update(Message::ActivateDraft(draft_id.clone()));
    let detail = drive_output(task).await;
    assert!(matches!(
        &detail,
        Message::ThreadDetailLoaded(_, Ok(Some(detail))) if detail.messages.len() == 1
    ));
    let load_task = state.update(detail);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.folder, StandardFolder::Trash);
    assert_eq!(
        state
            .message_view
            .quick_reply
            .draft
            .as_ref()
            .map(|d| d.body_text.clone()),
        Some(String::from("Trash body"))
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn truly_empty_thread_quick_reply_promotes_to_composer() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-empty-thread").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    {
        let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'Empty', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 0, 1000, 1000)",
            rusqlite::params![thread_id.as_str(), account_id.as_str()],
        )
        .expect("insert empty thread");
    }
    let draft_id = DraftId::new_v7();
    insert_draft_row(
        &paths,
        &account_id,
        &draft_id,
        Some(&thread_id),
        DraftKind::QuickReply,
        "Re: Empty",
        "Empty body",
    );
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        draft_id.clone(),
        Some(thread_id),
        None,
        DraftKind::QuickReply,
        "Re: Empty",
    )];
    let task = state.update(Message::ActivateDraft(draft_id.clone()));
    let detail = drive_output(task).await;
    assert!(matches!(
        &detail,
        Message::ThreadDetailLoaded(_, Ok(Some(detail))) if detail.messages.is_empty()
    ));
    let promote_task = state.update(detail);
    let promoted = drive_output(promote_task).await;
    let load_task = state.update(promoted);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.draft_id, draft_id);
    assert_eq!(composer.body.text(), "Empty body");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn missing_quick_reply_draft_exits_and_restores_the_banner() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-missing-draft").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Missing draft",
        "alice@example.com",
        false,
    );
    let quick = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply");
    let quick_id = quick.draft_id.clone();
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        quick_id.clone(),
        Some(thread_id),
        Some(StandardFolder::Inbox),
        DraftKind::QuickReply,
        "Re: Missing draft",
    )];
    let task = state.update(Message::ActivateDraft(quick_id.clone()));
    let detail = drive_output(task).await;
    let load_task = state.update(detail);
    core.discard_draft(&quick_id)
        .await
        .expect("remove the row before the load lands");
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);

    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.error_banner.as_deref(), Some("Draft not found"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_load_and_orphan_promote_failures_keep_the_banner() {
    let (root, _paths, core, mut state) = state_with_account("ui-quick-reply-load-failures").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let draft_id = DraftId::new_v7();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id);
    state.message_view.thread_id = Some(thread_id);
    state.message_view.quick_reply.preparing = true;
    state.message_view.quick_reply.opening_draft_id = Some(draft_id.clone());
    state.message_view.quick_reply.pending_draft_id = Some(DraftId::new_v7());
    let seq = state.message_view.quick_reply.seq;
    let _ = state.update(Message::QuickReplyDraftLoaded(
        seq,
        draft_id.clone(),
        Err(String::from("Load failed")),
    ));
    assert!(!state.message_view.quick_reply.preparing);
    assert!(state.message_view.quick_reply.opening_draft_id.is_none());
    assert!(state.message_view.quick_reply.pending_draft_id.is_none());
    assert_eq!(state.error_banner.as_deref(), Some("Load failed"));
    assert_eq!(state.surface, ActiveSurface::MessageView);

    state.message_view.quick_reply.preparing = true;
    state.message_view.quick_reply.opening_draft_id = Some(DraftId::new_v7());
    state.message_view.quick_reply.pending_draft_id = Some(DraftId::new_v7());
    let detail_seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        detail_seq,
        Err(String::from("Detail failed")),
    ));
    assert!(!state.message_view.quick_reply.preparing);
    assert!(state.message_view.quick_reply.opening_draft_id.is_none());
    assert!(state.message_view.quick_reply.pending_draft_id.is_none());
    assert_eq!(state.error_banner.as_deref(), Some("Detail failed"));
    assert_eq!(state.surface, ActiveSurface::MessageView);

    state.message_view.quick_reply.promoting = true;
    let _ = state.update(Message::QuickReplyOrphanPromoted(
        draft_id,
        Err(String::from("Promote failed")),
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.error_banner.as_deref(), Some("Promote failed"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_save_promote_and_discard_failures_keep_the_dock_state() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-failures").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Failure subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('F'),
    )));
    let seq = state.message_view.quick_reply.save_seq;
    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.quick_reply.pending_leave.is_some());
    let _ = state.update(Message::QuickReplySaved(
        quick_id.clone(),
        seq,
        Err(String::from("Save failed")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Save failed"));
    assert!(state.message_view.quick_reply.dirty);
    assert_eq!(
        state.message_view.quick_reply.save_status,
        crate::app::composer::ComposerSaveStatus::Dirty
    );
    assert!(state.message_view.quick_reply.pending_leave.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);

    state.message_view.quick_reply.dirty = false;
    state.message_view.quick_reply.save_status = crate::app::composer::ComposerSaveStatus::Saved;
    let _ = state.update(Message::QuickReplyExpand);
    assert!(state.message_view.quick_reply.promoting);
    let _ = state.update(Message::QuickReplyExpanded(
        quick_id.clone(),
        Err(String::from("Promote failed")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Promote failed"));
    assert!(!state.message_view.quick_reply.promoting);
    assert!(!state.message_view.quick_reply.expand_pending);
    assert_eq!(state.surface, ActiveSurface::MessageView);

    state.message_view.quick_reply.origin = QuickReplyOrigin::New;
    state.message_view.quick_reply.user_edited = false;
    state.message_view.quick_reply.dirty = false;
    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.quick_reply.pending_leave.is_some());
    let _ = state.update(Message::QuickReplyDiscarded(
        quick_id,
        Err(String::from("Discard failed")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Discard failed"));
    assert!(state.message_view.quick_reply.pending_leave.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reopened_quick_reply_keeps_its_row_on_back_and_close() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-reopened").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Reopen subject",
        "alice@example.com",
        false,
    );
    let quick = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply");
    let quick_id = quick.draft_id.clone();
    core.save_draft(mail_core::domain::SaveDraftRequest {
        draft_id: quick_id.clone(),
        account_id: account_id.clone(),
        sender_identity_id: quick.sender_identity_id.clone(),
        to_addrs: quick.to_addrs.clone(),
        cc_addrs: quick.cc_addrs.clone(),
        bcc_addrs: quick.bcc_addrs.clone(),
        subject: quick.subject.clone(),
        body_text: String::from("Keep me"),
    })
    .await
    .expect("save quick reply");

    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        quick_id.clone(),
        Some(thread_id.clone()),
        Some(StandardFolder::Inbox),
        DraftKind::QuickReply,
        "Re: Reopen subject",
    )];
    let task = state.update(Message::ActivateDraft(quick_id.clone()));
    let detail = drive_output(task).await;
    let task = state.update(detail);
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);
    assert_eq!(
        state.message_view.quick_reply.origin,
        QuickReplyOrigin::Reopened
    );
    assert_eq!(
        state
            .message_view
            .quick_reply
            .draft
            .as_ref()
            .map(|d| d.body_text.clone()),
        Some(String::from("Keep me"))
    );

    let _ = state.update(Message::BackFromMessageView);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(count_drafts(&paths), 1);
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("Keep me"));

    state.mailbox.draft_page.rows = vec![draft_summary(
        &account_id,
        quick_id.clone(),
        Some(thread_id),
        Some(StandardFolder::Inbox),
        DraftKind::QuickReply,
        "Re: Reopen subject",
    )];
    let task = state.update(Message::ActivateDraft(quick_id.clone()));
    let detail = drive_output(task).await;
    let task = state.update(detail);
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);
    assert_eq!(
        state.message_view.quick_reply.origin,
        QuickReplyOrigin::Reopened
    );

    let close_task = state.update(Message::CloseRequested(window::Id::unique()));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(count_drafts(&paths), 1, "a reopened unedited dock is kept");
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("Keep me"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;
}

#[tokio::test]
async fn quick_reply_keyboard_subscription_maps_tab_to_dock_focus() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-keyboard-sub").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Keyboard subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    // The dock owns keys only after the Message View QuickReply stop hands focus to it.
    state.message_view.quick_reply.focus = Some(QuickReplyFocus::Body);

    let tab = Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(Named::Tab),
        modified_key: Key::Named(Named::Tab),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    });
    let win = window::Id::unique();
    let messages = {
        let mut recipes = subscription::into_recipes(state.subscription());
        assert_eq!(recipes.len(), 5, "dock listener must attach");
        let listener = recipes.pop().expect("keyboard listener recipe");
        let input = stream::iter([subscription::Event::Interaction {
            window: win,
            event: tab,
            status: event::Status::Ignored,
        }])
        .boxed();
        listener.stream(input).collect::<Vec<_>>().await
    };
    assert!(matches!(
        messages.as_slice(),
        [Message::QuickReplyFocusMove(1)]
    ));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn unedited_close_and_early_leave_leave_no_quick_reply_row() {
    // Closing a loaded dock before any edit discards the auto-created row.
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-close-empty").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Close empty",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(count_drafts(&paths), 1);
    let close_task = state.update(Message::CloseRequested(window::Id::unique()));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(count_drafts(&paths), 0);
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;

    // Leaving before the create lands sweeps the row when the result arrives.
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-early-leave").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Early leave",
        "alice@example.com",
        false,
    );
    let task = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: thread_id.clone(),
    });
    let detail = drive_output(task).await;
    let create_task = state.update(detail);
    assert!(create_task.units() > 0);
    let back_task = state.update(Message::BackFromMessageView);
    let _ = drive_all_tasks(back_task).await;
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    let created = drive_output(create_task).await;
    let discard_task = state.update(created);
    let _ = drive_all_tasks(discard_task).await;
    assert_eq!(
        count_drafts(&paths),
        0,
        "a create that lands after leaving must be swept"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);

    // A create that lands after close is swept when its completion is handled.
    let (root, paths, core, mut state) =
        state_with_account("ui-quick-reply-close-late-create").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Close late create",
        "alice@example.com",
        false,
    );
    let minted = DraftId::new_v7();
    let draft = core
        .get_or_create_quick_reply_draft(minted.clone(), thread_id.clone())
        .await
        .expect("quick reply");
    assert_eq!(draft.draft_id, minted);
    let blob_dir = paths.draft_blob_dir(&draft.account_id, &draft.draft_id);
    std::fs::create_dir_all(&blob_dir).expect("draft blob dir");
    std::fs::write(blob_dir.join("stale.bin"), b"stale").expect("draft blob");
    assert_eq!(count_drafts(&paths), 1);

    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id);
    state.message_view.thread_id = Some(thread_id);
    state.shutting_down = true;
    let seq = state.message_view.quick_reply.seq;
    let sweep = state.update(Message::QuickReplyDraftCreated(
        seq,
        minted.clone(),
        Ok(draft),
    ));
    assert!(sweep.units() > 0, "the late create must dispatch the sweep");
    let _ = drive_all_tasks(sweep).await;
    assert_eq!(
        count_drafts(&paths),
        0,
        "a create that lands after close must leave no row"
    );
    assert!(
        !blob_dir.exists(),
        "the stale draft blob directory must be gone"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_save_runs_after_composer_opens() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-save-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Save beside composer",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('C'),
    )));
    let seq = state.message_view.quick_reply.save_seq;

    let create_task = state.update(Message::ReplyFromMessageView);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    assert_eq!(state.surface, ActiveSurface::Composer);

    let save_task = state.update(Message::QuickReplyAutoSaveDue(quick_id.clone(), seq));
    assert!(save_task.units() > 0);
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);
    assert_eq!(draft_body(&paths, &quick_id).as_deref(), Some("C"));
    assert!(!state.message_view.quick_reply.dirty);
    assert_eq!(state.surface, ActiveSurface::Composer);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn open_thread_with_existing_quick_reply_marks_reopened_and_preserves() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-open-existing").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Existing subject",
        "alice@example.com",
        false,
    );
    let quick = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply");
    let quick_id = quick.draft_id.clone();
    core.save_draft(mail_core::domain::SaveDraftRequest {
        draft_id: quick_id.clone(),
        account_id: account_id.clone(),
        sender_identity_id: quick.sender_identity_id.clone(),
        to_addrs: quick.to_addrs.clone(),
        cc_addrs: quick.cc_addrs.clone(),
        bcc_addrs: quick.bcc_addrs.clone(),
        subject: quick.subject.clone(),
        body_text: String::from("Existing body"),
    })
    .await
    .expect("save quick reply");

    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(
        state.message_view.quick_reply.origin,
        QuickReplyOrigin::Reopened
    );
    assert_eq!(
        state
            .message_view
            .quick_reply
            .draft
            .as_ref()
            .map(|d| d.body_text.clone()),
        Some(String::from("Existing body"))
    );

    let _ = state.update(Message::BackFromMessageView);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(count_drafts(&paths), 1);
    assert_eq!(
        draft_body(&paths, &quick_id).as_deref(),
        Some("Existing body")
    );

    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(
        state.message_view.quick_reply.origin,
        QuickReplyOrigin::Reopened
    );
    let close_task = state.update(Message::CloseRequested(window::Id::unique()));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(count_drafts(&paths), 1);
    assert_eq!(
        draft_body(&paths, &quick_id).as_deref(),
        Some("Existing body")
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;
}

#[tokio::test]
async fn quick_reply_focus_operations_and_expand_activation_work() {
    let (root, paths, core, mut state) =
        state_with_account("ui-quick-reply-focus-activation").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Focus subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();

    let focus_task = state.update(Message::QuickReplyFocusMove(1));
    assert!(focus_task.units() > 0);
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body)
    );
    let focus_task = state.update(Message::QuickReplyFocusMove(-1));
    assert!(focus_task.units() > 0);
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Send)
    );
    let clear_task = state.update(Message::QuickReplyClearFocus);
    assert!(clear_task.units() > 0);
    assert_eq!(state.message_view.quick_reply.focus, None);

    let _ = state.update(Message::QuickReplyFocusMove(-1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Send)
    );
    let _ = state.update(Message::QuickReplyFocusMove(1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body)
    );
    let _ = state.update(Message::QuickReplyFocusMove(1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Expand)
    );
    let enter = Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(Named::Enter),
        modified_key: Key::Named(Named::Enter),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    });
    let activate = map_quick_reply_key_event(enter, event::Status::Ignored, window::Id::unique())
        .expect("Enter must activate the focused dock control");
    assert!(matches!(activate, Message::QuickReplyActivateFocus));
    let space = Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(Named::Space),
        modified_key: Key::Named(Named::Space),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: Some(" ".into()),
        repeat: false,
    });
    assert!(matches!(
        map_quick_reply_key_event(space, event::Status::Ignored, window::Id::unique()),
        Some(Message::QuickReplyActivateFocus)
    ));
    let promote_task = state.update(activate);
    assert!(promote_task.units() > 0);
    let promoted = drive_output(promote_task).await;
    let load_task = state.update(promoted);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let loaded = drive_output(load_task).await;
    let _ = state.update(loaded);
    assert_eq!(
        state.composer.as_ref().map(|c| c.draft_id.clone()),
        Some(quick_id)
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn expand_save_error_clears_expand_pending_and_keeps_dock_usable() {
    let (root, paths, core, mut state) =
        state_with_account("ui-quick-reply-expand-save-error").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Expand error subject",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let _ = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('E'),
    )));
    let seq = state.message_view.quick_reply.save_seq;
    let _ = state.update(Message::QuickReplyExpand);
    assert!(state.message_view.quick_reply.expand_pending);

    let _ = state.update(Message::QuickReplySaved(
        quick_id,
        seq,
        Err(String::from("Expand save failed")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Expand save failed"));
    assert!(!state.message_view.quick_reply.expand_pending);
    assert!(!state.message_view.quick_reply.promoting);
    assert!(state.message_view.quick_reply.dirty);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(state.message_view.quick_reply.draft.is_some());

    let edit = state.update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('F'),
    )));
    assert!(
        edit.units() > 0,
        "the dock must still accept edits after a failed expand save"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn merge_with_a_clean_auto_created_dock_discards_it() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-merge-clean").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Clean merge",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    assert_eq!(state.message_view.quick_reply.origin, QuickReplyOrigin::New);
    assert!(!state.message_view.quick_reply.user_edited);
    assert_eq!(count_drafts(&paths), 1);

    let surviving = ThreadId::new_v7();
    let merge_task = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: account_id.clone(),
        surviving_thread_id: surviving.clone(),
        merged_thread_ids: vec![thread_id.clone()],
    }));
    assert!(merge_task.units() >= 2);
    let _ = drive_all_tasks(merge_task).await;
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&surviving));
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(
        count_drafts(&paths),
        0,
        "a clean auto-created dock must not be re-adopted after a merge"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn in_flight_triage_keeps_a_suppressed_thread_unread() {
    let (root, _paths, core, mut state) =
        state_with_account("ui-quick-reply-in-flight-triage").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id.clone());
    state.message_view.folder = StandardFolder::Inbox;
    state.message_view.auto_marked_read = true;
    state.message_view.suppress_auto_mark_read = true;
    state.message_view.in_flight_triage = 1;
    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(
        seq,
        Ok(Some(sample_detail(
            &account_id,
            &thread_id,
            &message_id,
            MessageBodyState::Cached,
            true,
        ))),
    ));
    let detail = state.message_view.detail.as_ref().expect("detail");
    assert!(detail.is_unread, "suppressed drafts must stay unread");
    assert!(detail.messages[0].is_unread);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

fn seed_dock_with_draft(state: &mut AppState) -> DraftId {
    let account_id = state.active_account().expect("account").account_id.clone();
    let draft_id = DraftId::new_v7();
    let thread_id = ThreadId::new_v7();
    let draft = LocalDraft {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        thread_id: Some(thread_id.clone()),
        draft_kind: DraftKind::QuickReply,
        sender_identity_id: None,
        to_addrs: vec![String::from("alice@example.test")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: String::from("Re: Quarterly review"),
        body_text: String::from("Reply body"),
        in_reply_to: None,
        references_header: None,
        attachments: Vec::new(),
        updated_at: String::new(),
        updated_at_ms: 0,
    };
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id);
    state.message_view.thread_id = Some(thread_id);
    state.message_view.folder = StandardFolder::Inbox;
    let quick = &mut state.message_view.quick_reply;
    quick.draft = Some(draft);
    quick.body = text_editor::Content::with_text("Reply body");
    quick.last_body_text = String::from("Reply body");
    quick.user_edited = true;
    quick.dirty = false;
    quick.preparing = false;
    draft_id
}

#[tokio::test]
async fn quick_reply_send_is_keyboard_reachable_and_busy_blocks_resurrection() {
    let (root, _paths, core, mut state) = state_with_account("ui-quick-reply-send-busy").await;
    let draft_id = seed_dock_with_draft(&mut state);

    state.message_view.quick_reply.save_status = crate::app::composer::ComposerSaveStatus::Saving;
    assert_eq!(
        state.update(Message::QuickReplySend).units(),
        0,
        "Send stays disabled while a save is in flight"
    );
    assert!(!state.message_view.quick_reply.sending);
    state.message_view.quick_reply.save_status = crate::app::composer::ComposerSaveStatus::Idle;

    state.message_view.quick_reply.focus = Some(QuickReplyFocus::Send);
    let task = state.update(Message::QuickReplyActivateFocus);
    assert!(task.units() > 0, "focused Send must dispatch");
    assert!(state.message_view.quick_reply.sending);

    assert_eq!(
        state
            .update(Message::QuickReplyBodyAction(text_editor::Action::Edit(
                text_editor::Edit::Insert('x')
            )))
            .units(),
        0
    );
    assert_eq!(state.message_view.quick_reply.body.text(), "Reply body");
    assert_eq!(state.update(Message::QuickReplyExpand).units(), 0);
    assert_eq!(state.update(Message::BackFromMessageView).units(), 0);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.quick_reply.draft_id(), Some(&draft_id));

    let result = drive_output(task).await;
    let _ = state.update(result);
    assert!(!state.message_view.quick_reply.sending);
    assert!(
        state.message_view.quick_reply.draft.is_some(),
        "a failed send preserves the dock"
    );
    assert_eq!(state.error_banner.as_deref(), Some("Draft not found"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_send_success_clears_the_dock_and_reloads() {
    let (root, _paths, core, mut state) = state_with_account("ui-quick-reply-send-ok").await;
    let draft_id = seed_dock_with_draft(&mut state);
    state.message_view.quick_reply.sending = true;

    let task = state.update(Message::QuickReplySent(draft_id, Ok(())));
    assert!(task.units() > 0, "success reloads the thread and mailbox");
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(state.message_view.quick_reply.draft.is_none());
    assert!(state.message_view.quick_reply.draft_id().is_none());
    assert!(state.error_banner.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reply_requires_a_received_source() {
    let (root, _paths, core, mut state) = state_with_account("ui-reply-source").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id.clone());

    let sent_id = MessageId::new_v7();
    let mut detail = sample_detail(
        &account_id,
        &thread_id,
        &sent_id,
        MessageBodyState::Cached,
        false,
    );
    detail.messages[0].standard_folder = StandardFolder::Sent;
    state.message_view.detail = Some(detail);
    drop(state.view());

    let task = state.update(Message::ReplyFromMessageView);
    assert_eq!(task.units(), 0, "a Sent-only thread cannot open a reply");
    assert!(state.composer.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(
        state.error_banner.as_deref(),
        Some("No message to reply to")
    );

    let task = state.update(Message::ReplyAllFromMessageView);
    assert_eq!(task.units(), 0);
    assert!(state.composer.is_none());

    let trash_id = MessageId::new_v7();
    let mut detail = sample_detail(
        &account_id,
        &thread_id,
        &trash_id,
        MessageBodyState::Cached,
        false,
    );
    detail.messages[0].standard_folder = StandardFolder::Trash;
    let mut junk = detail.messages[0].clone();
    junk.message_id = MessageId::new_v7();
    junk.standard_folder = StandardFolder::Junk;
    detail.messages.push(junk);
    state.message_view.detail = Some(detail);
    drop(state.view());

    let task = state.update(Message::ReplyFromMessageView);
    assert_eq!(task.units(), 0, "Trash and Junk are not replyable sources");
    assert!(state.composer.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_quick_reply_send_completion_clears_without_reload() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-sent-stale").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Stale send",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();

    state.message_view.quick_reply.sending = true;
    state.surface = ActiveSurface::MailboxList;
    let failed = state.update(Message::QuickReplySent(
        quick_id.clone(),
        Err(String::from("send failed")),
    ));
    assert_eq!(failed.units(), 0);
    assert!(!state.message_view.quick_reply.sending);
    assert_eq!(state.error_banner.as_deref(), Some("send failed"));
    assert!(state.message_view.quick_reply.draft.is_some());

    state.message_view.quick_reply.sending = true;
    let sent = state.update(Message::QuickReplySent(quick_id, Ok(())));
    assert_eq!(sent.units(), 0, "a stale completion must not reload");
    assert!(!state.message_view.quick_reply.sending);
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_expand_completion_does_not_replace_active_composer() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-expand-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Expand beside composer",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    let quick_draft = state
        .message_view
        .quick_reply
        .draft
        .clone()
        .expect("quick reply");

    let created = drive_output(state.update(Message::ComposeRequested)).await;
    let _ = state.update(created);
    let composer_id = state.composer.as_ref().expect("composer").draft_id.clone();
    assert_eq!(state.surface, ActiveSurface::Composer);

    let task = state.update(Message::QuickReplyExpanded(quick_id, Ok(quick_draft)));
    assert!(task.units() > 0, "the stale expand reloads the mailbox");
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert_eq!(
        state.composer.as_ref().expect("composer").draft_id,
        composer_id
    );
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(
        count_drafts(&paths),
        2,
        "the promoted draft stays in Drafts"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_quick_reply_discard_completion_skips_the_leave() {
    let (root, paths, core, mut state) = state_with_account("ui-quick-reply-discard-stale").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Stale discard",
        "alice@example.com",
        false,
    );
    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick_id = state
        .message_view
        .quick_reply
        .draft
        .as_ref()
        .expect("quick reply")
        .draft_id
        .clone();
    state.message_view.quick_reply.pending_leave = Some(QuickReplyLeave::Back);
    state.surface = ActiveSurface::MailboxList;

    let task = state.update(Message::QuickReplyDiscarded(quick_id, Ok(())));
    assert_eq!(task.units(), 0, "a stale discard must not run the leave");
    assert!(state.message_view.quick_reply.pending_leave.is_none());
    assert!(state.message_view.quick_reply.draft.is_none());
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn format_message_timestamp_handles_positive_negative_zero_half_hour_and_invalid_fallbacks() {
    use crate::app::message_view::format_message_timestamp_in_tz;

    let tz_plus8 = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    let tz_plus530 = jiff::tz::TimeZone::fixed(
        jiff::tz::Offset::from_seconds(5 * 3600 + 30 * 60).expect("valid +5:30 offset"),
    );
    let tz_utc = jiff::tz::TimeZone::UTC;
    let tz_minus5 = jiff::tz::TimeZone::fixed(jiff::tz::offset(-5));
    let tz_minus330 = jiff::tz::TimeZone::fixed(
        jiff::tz::Offset::from_seconds(-(3 * 3600 + 30 * 60)).expect("valid -3:30 offset"),
    );

    assert_eq!(
        format_message_timestamp_in_tz("2026-12-03T04:12:00Z", 0, &tz_plus8),
        "Thursday, 3 December 2026 (12:12 UTC+8)"
    );
    assert_eq!(
        format_message_timestamp_in_tz("2026-12-03T04:12:00Z", 0, &tz_plus530),
        "Thursday, 3 December 2026 (09:42 UTC+5:30)"
    );
    assert_eq!(
        format_message_timestamp_in_tz("2026-12-03T04:12:00Z", 0, &tz_utc),
        "Thursday, 3 December 2026 (04:12 UTC+0)"
    );
    assert_eq!(
        format_message_timestamp_in_tz("2026-12-03T04:12:00Z", 0, &tz_minus5),
        "Wednesday, 2 December 2026 (23:12 UTC-5)"
    );
    assert_eq!(
        format_message_timestamp_in_tz("2026-12-03T04:12:00Z", 0, &tz_minus330),
        "Thursday, 3 December 2026 (00:42 UTC-3:30)"
    );

    let ts_ms = "2026-12-03T04:12:00Z"
        .parse::<jiff::Timestamp>()
        .expect("ts")
        .as_millisecond();
    assert_eq!(
        format_message_timestamp_in_tz("", ts_ms, &tz_plus8),
        "Thursday, 3 December 2026 (12:12 UTC+8)"
    );
    assert_eq!(
        format_message_timestamp_in_tz("not-a-date", ts_ms, &tz_plus8),
        "Thursday, 3 December 2026 (12:12 UTC+8)"
    );

    assert_eq!(
        format_message_timestamp_in_tz("  invalid-timestamp  ", 0, &tz_plus8),
        "invalid-timestamp"
    );
}

#[tokio::test]
async fn message_view_renders_centered_responsive_layouts_and_loading_states() {
    let (root, _paths, core, mut state) = state_with_account("ui-msg-view-responsive").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let msg_id = MessageId::new_v7();

    state.surface = ActiveSurface::MessageView;
    state.message_view.loading = true;
    assert!(state.has_active_loading());
    for w in [640.0, 720.0, 1040.0, 1440.0, 1920.0] {
        let _ = state.update(Message::WindowResized(Size::new(w, 900.0)));
        let _ = state.view();
    }

    state.message_view.loading = false;
    state.message_view.detail = Some(sample_detail(
        &account_id,
        &thread_id,
        &msg_id,
        MessageBodyState::HeadersOnly,
        false,
    ));
    state
        .message_view
        .body_statuses
        .insert(msg_id.clone(), MessageBodyFetchStatus::Fetching);
    assert!(state.has_active_loading());
    let _ = state.view();

    state
        .message_view
        .body_statuses
        .insert(msg_id.clone(), MessageBodyFetchStatus::Offline);
    assert!(!state.has_active_loading());

    state.message_view.detail = Some(sample_detail(
        &account_id,
        &thread_id,
        &msg_id,
        MessageBodyState::Cached,
        false,
    ));
    assert!(!state.has_active_loading());
    for w in [640.0, 720.0, 1040.0, 1440.0, 1920.0] {
        let _ = state.update(Message::WindowResized(Size::new(w, 900.0)));
        let _ = state.view();
    }

    // Cached HTML message in Preparing state activates loading ticks, clearing in plain-text mode.
    let mut html_detail = sample_detail(
        &account_id,
        &thread_id,
        &msg_id,
        MessageBodyState::Cached,
        false,
    );
    html_detail.messages[0].raw_html = Some(String::from("<p>Hello</p>"));
    state.message_view.detail = Some(html_detail);
    state.message_view.html_states.insert(
        msg_id.clone(),
        crate::app::message_view::MessageHtmlState::Preparing,
    );
    assert!(state.has_active_loading());
    let _ = state.view();

    state.message_view.plain_text_mode = true;
    assert!(!state.has_active_loading());
    let _ = state.view();

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
