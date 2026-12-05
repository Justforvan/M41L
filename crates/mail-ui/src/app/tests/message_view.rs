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

fn sample_detail(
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

#[test]
fn html_reading_cid_raster_vs_svg_panic_degradation_and_hyperlink_validation() {
    use std::collections::HashMap;

    use mail_render::links::MailtoTarget;

    use crate::app::message_view::{
        MessageHtmlState, prepare_html_session_blocking, run_with_panic_containment,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-html-3-2", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    let mid_html = MessageId::new_v7();
    let mid_empty = MessageId::new_v7();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });

    let html_body = r#"
        <script>alert('xss')</script>
        <style>body { background: url(https://tracker.example/bg.png); }</style>
        <h1>Welcome</h1>
        <p style="position:fixed; background-image:url(https://tracker.example/p.gif); behavior:url(x.htc)">
            Visit <a href="https://example.com/a">site</a> or
            <a href="mailto:alice@example.com?subject=Hi">email</a>.
        </p>
        <img src="cid:<Logo@Example>" alt="Logo">
        <img src="cid:evil-svg" alt="Blocked SVG">
        <img src="https://cdn.example/remote.png" alt="Remote">
    "#;

    let mut detail = sample_detail(
        &acct_id,
        &tid,
        &mid_html,
        MessageBodyState::Cached,
        false,
    );
    detail.messages[0].body_plain = String::from("Plain fallback text");
    detail.messages[0].raw_plain = Some(String::from("Plain fallback text"));
    detail.messages[0].raw_html = Some(html_body.to_owned());
    detail.messages.push(ThreadMessageDetail {
        message_id: mid_empty.clone(),
        account_id: acct_id.clone(),
        standard_folder: StandardFolder::Inbox,
        from_name: String::from("Empty"),
        from_address: String::from("empty@example.test"),
        to_addresses: Vec::new(),
        cc_addresses: Vec::new(),
        subject: String::from("Empty body"),
        snippet: String::new(),
        received_at: String::from("2026-12-05T10:05:00Z"),
        received_at_ms: 2_000,
        is_unread: false,
        is_starred: false,
        has_attachments: false,
        body_state: MessageBodyState::Cached,
        body_plain: String::new(),
        raw_plain: None,
        raw_html: None,
    });

    let seq = state.message_view.detail_seq;
    let prep_task = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(detail))));
    assert!(prep_task.units() > 0);
    assert!(matches!(
        state.message_view.html_states.get(&mid_html),
        Some(MessageHtmlState::Preparing)
    ));

    // Prepare blocking HTML session with one valid PNG cid and one invalid SVG cid.
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    let mut cid_blobs = HashMap::new();
    cid_blobs.insert(String::from("<LOGO@EXAMPLE>"), png_bytes);
    cid_blobs.insert(
        String::from("evil-svg"),
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec(),
    );
    let session = prepare_html_session_blocking(
        html_body.to_owned(),
        Some(String::from("Plain fallback text")),
        cid_blobs,
    )
    .expect("blocking html session succeeds");

    assert_eq!(session.theme().max_width_px, 920);
    assert!(session.cid_image("logo@example").is_some());
    assert!(session.cid_image("evil-svg").is_none());
    assert_eq!(
        session.remote_image_urls(),
        &[
            String::from("https://tracker.example/p.gif"),
            String::from("https://cdn.example/remote.png"),
        ]
    );

    let html_seq = state.message_view.html_seq;
    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid_html.clone(),
        Ok(session),
    ));
    match state.message_view.html_states.get(&mid_html) {
        Some(MessageHtmlState::Ready(prepared)) => {
            assert!(prepared.cid_handles.contains_key("logo@example"));
            assert!(!prepared.cid_handles.contains_key("evil-svg"));
        }
        other => panic!("expected Ready HTML session, got {other:?}"),
    }
    // Render view with both Ready HTML paper frame and empty selectable plain-text body.
    let _ = state.view();

    // Synthetic panic inside catch_unwind degrades cleanly to plain_fallback without crashing.
    let panic_res: Result<(), &'static str> =
        run_with_panic_containment(|| panic!("synthetic html render panic"));
    assert_eq!(panic_res, Err("html_render_panicked"));

    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid_html.clone(),
        Err("html_render_panicked"),
    ));
    assert!(matches!(
        state.message_view.html_states.get(&mid_html),
        Some(MessageHtmlState::DegradedPlain(text)) if text == "Plain fallback text"
    ));
    assert!(state.error_banner.is_none());
    let _ = state.view();

    // Oversized HTML (> 5 MB) fails prepare cleanly.
    let oversized = "x".repeat(mail_render::sanitize::MAX_RAW_HTML_BYTES + 1);
    assert!(prepare_html_session_blocking(oversized, None, HashMap::new()).is_err());

    // Hyperlink validation routing: https -> external opener, mailto -> internal effect,
    // dangerous schemes & UNC paths -> silent rejection.
    let _ = state.update(Message::OpenHyperlink(String::from("https://example.com/a")));
    assert_eq!(
        state.opened_external_urls,
        vec![String::from("https://example.com/a")]
    );
    assert!(state.last_mailto_effect.is_none());

    let _ = state.update(Message::OpenHyperlink(String::from(
        "mailto:alice@example.com?subject=Hi",
    )));
    assert_eq!(
        state.last_mailto_effect,
        Some(MailtoTarget {
            to: vec![String::from("alice@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: Some(String::from("Hi")),
            body: None,
        })
    );

    let prev_mailto = state.last_mailto_effect.clone();
    for rejected in [
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
        "data:text/html,x",
        r"\\server\share\a.exe",
        "https://example.com/bad\r\n",
    ] {
        let _ = state.update(Message::OpenHyperlink(String::from(rejected)));
    }
    assert_eq!(state.opened_external_urls.len(), 1);
    assert_eq!(state.last_mailto_effect, prev_mailto);
    assert!(state.error_banner.is_none());

    // (a) BodyFetched with raw_html: Some(...) transitions to Preparing and spawns prep task.
    let mid_fetched = MessageId::new_v7();
    if let Some(d) = state.message_view.detail.as_mut() {
        d.messages.push(ThreadMessageDetail {
            message_id: mid_fetched.clone(),
            account_id: acct_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Old"),
            from_address: String::from("old@example.test"),
            to_addresses: Vec::new(),
            cc_addresses: Vec::new(),
            subject: String::from("Old HTML"),
            snippet: String::new(),
            received_at: String::from("2025-01-01T10:00:00Z"),
            received_at_ms: 3_000,
            is_unread: false,
            is_starred: false,
            has_attachments: false,
            body_state: MessageBodyState::HeadersOnly,
            body_plain: String::new(),
            raw_plain: None,
            raw_html: None,
        });
    }
    let fetch_seq = state.message_view.body_fetch_seq;
    let body_fetched_task = state.update(Message::BodyFetched(
        fetch_seq,
        mid_fetched.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid_fetched.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Fetched plain"),
            raw_plain: Some(String::from("Fetched plain")),
            raw_html: Some(String::from("<p>Fetched <b>HTML</b></p>")),
            snippet: String::from("Fetched plain"),
            has_attachments: false,
        }),
    ));
    assert!(body_fetched_task.units() > 0);
    assert!(matches!(
        state.message_view.html_states.get(&mid_fetched),
        Some(MessageHtmlState::Preparing)
    ));

    // Duplicate BodyFetched for an already-prepared HTML message does not reset or re-spawn.
    let dup_task = state.update(Message::BodyFetched(
        fetch_seq,
        mid_fetched.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid_fetched.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Fetched plain"),
            raw_plain: Some(String::from("Fetched plain")),
            raw_html: Some(String::from("<p>Fetched <b>HTML</b></p>")),
            snippet: String::from("Fetched plain"),
            has_attachments: false,
        }),
    ));
    assert_eq!(dup_task.units(), 0);

    // (b) OpenHyperlink is ignored while a confirmation modal is open.
    state.message_view.folder = StandardFolder::Trash;
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ExpungeFromTrash,
    ));
    assert!(state.modal.is_some());
    let prev_urls_len = state.opened_external_urls.len();
    let _ = state.update(Message::OpenHyperlink(String::from(
        "https://blocked-by-modal.example/path",
    )));
    assert_eq!(state.opened_external_urls.len(), prev_urls_len);
    state.modal = None;

    // (c) Real OpenThread and BackFromMessageView transitions clear html_states and bump html_seq.
    let old_seq = state.message_view.html_seq;
    assert!(!state.message_view.html_states.is_empty());
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: ThreadId::new_v7(),
    });
    assert!(state.message_view.html_states.is_empty());
    assert_ne!(state.message_view.html_seq, old_seq);
    let _ = state.update(Message::HtmlSessionPrepared(
        old_seq,
        mid_fetched.clone(),
        Err("stale_ignored"),
    ));
    assert!(state.message_view.html_states.is_empty());

    let seq_before_back = state.message_view.html_seq;
    state
        .message_view
        .html_states
        .insert(mid_fetched.clone(), MessageHtmlState::Preparing);
    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.html_states.is_empty());
    assert_ne!(state.message_view.html_seq, seq_before_back);
    let _ = state.update(Message::HtmlSessionPrepared(
        seq_before_back,
        mid_fetched.clone(),
        Err("stale_after_back"),
    ));
    assert!(state.message_view.html_states.is_empty());

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}
