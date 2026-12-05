//! Unit tests for Story 3.1 `ActiveSurface::MessageView`: open/back scroll preservation,
//! optimistic mark-read on open, reading-view triage parity + Trash confirmation modal,
//! `CoreEvent::ThreadMerged` live remapping, and `HeadersOnly` online skeleton / offline retry states.

use std::sync::Arc;

use iced::Size;
use mail_core::domain::{
    AccountId, AppSnapshot, FetchedBodyDetail, MailboxScope, MessageBodyState, MessageId,
    StandardFolder, ThreadDetail, ThreadId, ThreadListPage, ThreadListRow, ThreadMessageDetail,
    ThreadTriageAction, TriageOutcome,
};
use mail_core::service::{CoreEvent, RefreshSignal};

use super::{boot_test_core, dummy_account};
use crate::app::message_view::{BodyFetchError, MessageBodyFetchStatus};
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
    assert!(state.message_view.detail.as_ref().expect("detail").is_unread);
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
    assert!(state.message_view.detail.as_ref().expect("detail").is_unread);

    // Star toggles optimistically.
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::SetStarred(true),
    ));
    assert!(state.message_view.detail.as_ref().expect("detail").is_starred);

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
    };
    let snap_seq = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(snap_only_acct2)));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.message_view.thread_id.is_none());

    // Open thread on acct2, then SnapshotLoaded (1 -> 0) exits to SignIn and clears message_view.
    let tid2 = ThreadId::new_v7();
    let _ = state.update(Message::OpenThread {
        account_id: acct2_id.clone(),
        thread_id: tid2.clone(),
    });
    assert_eq!(state.surface, ActiveSurface::MessageView);
    let snap_empty = AppSnapshot {
        settings: snap.settings.clone(),
        accounts: Vec::new(),
    };
    let snap_seq2 = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq2, Ok(snap_empty)));
    assert_eq!(state.surface, ActiveSurface::SignIn);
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

    let mut two_msg_detail = sample_detail(
        &acct_id,
        &tid,
        &mid_inbox,
        MessageBodyState::Cached,
        true,
    );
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
    let _ = state.update(Message::ThreadDetailLoaded(
        seq,
        Ok(Some(two_msg_detail)),
    ));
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
    assert!(!state.message_view.detail.as_ref().expect("detail").is_unread);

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
