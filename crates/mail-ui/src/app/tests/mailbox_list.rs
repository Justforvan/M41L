//! Unit tests for Story 2.2 `MailboxList` virtualization, floating menus, empty states, and fallback.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::futures::StreamExt;
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::window;
use iced_runtime::{Action, task};
use mail_core::domain::{
    DraftId, DraftListPage, DraftPrefill, MailboxScope, StandardFolder, SyncConnectivity,
    SyncStatus, ThreadId, ThreadListPage, ThreadListRow,
};
use mail_core::service::{CoreEvent, RefreshSignal};

use super::{boot_test_core, dummy_account};

async fn drive_output_skipping_actions(task_val: iced::Task<Message>) -> Message {
    let mut stream = task::into_stream(task_val).expect("task must produce stream");
    loop {
        if let Action::Output(message) = stream.next().await.expect("task stream must yield action")
        {
            return message;
        }
    }
}
use crate::app::mailbox_list::{
    FloatingMenu, MAILBOX_PAGE_SIZE, MailboxListState, PageNavItem, format_row_timestamp,
    map_floating_menu_event, map_mailbox_row_key_event, visible_page_items,
};
use crate::app::modal::{ConfirmationModal, FocusTarget};
use crate::app::{ActiveSurface, AppState, Message};

#[test]
fn pagination_window_page_counts_item_ranges_and_visible_page_items() {
    assert_eq!(MAILBOX_PAGE_SIZE, 25);
    assert_eq!(MailboxListState::total_pages_for(0), 0);
    assert_eq!(MailboxListState::total_pages_for(1), 1);
    assert_eq!(MailboxListState::total_pages_for(25), 1);
    assert_eq!(MailboxListState::total_pages_for(26), 2);
    assert_eq!(MailboxListState::total_pages_for(142), 6);

    assert_eq!(MailboxListState::clamp_page_for(5, 0), 0);
    assert_eq!(MailboxListState::clamp_page_for(5, 25), 0);
    assert_eq!(MailboxListState::clamp_page_for(5, 50), 1);
    assert_eq!(MailboxListState::clamp_page_for(1, 50), 1);

    assert_eq!(MailboxListState::page_item_range(0, 0, 0), None);
    assert_eq!(
        MailboxListState::page_item_range(0, 25, 142),
        Some((1, 25, 142))
    );
    assert_eq!(
        MailboxListState::page_item_range(25, 25, 142),
        Some((26, 50, 142))
    );
    assert_eq!(
        MailboxListState::page_item_range(125, 17, 142),
        Some((126, 142, 142))
    );

    assert_eq!(visible_page_items(0, 0), Vec::new());
    assert_eq!(
        visible_page_items(0, 4),
        vec![
            PageNavItem::Page(0),
            PageNavItem::Page(1),
            PageNavItem::Page(2),
            PageNavItem::Page(3),
        ]
    );
    assert_eq!(
        visible_page_items(4, 10),
        vec![
            PageNavItem::Page(0),
            PageNavItem::Ellipsis,
            PageNavItem::Page(3),
            PageNavItem::Page(4),
            PageNavItem::Page(5),
            PageNavItem::Ellipsis,
            PageNavItem::Page(9),
        ]
    );

    let mut state = MailboxListState::new();
    assert_eq!(state.current_query_window(), (0, 25));
    state.current_page = 3;
    assert_eq!(state.current_query_window(), (75, 25));
    assert_eq!(state.current_draft_query_window(), (75, 25));
}

#[test]
fn floating_menu_keyboard_navigation_focus_restoration_and_modal_guard() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-popovers", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let mut acct1 = dummy_account();
    acct1.display_name = String::from("Work");
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Personal");
    let acct1_id = acct1.account_id.clone();
    snap.accounts = vec![acct1, acct2];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;

    // Open Folder Dropdown -> ArrowUp wraps from 0 (Inbox) to 5 (Junk), Enter selects Junk + restores focus.
    let _ = state.update(Message::ToggleFolderDropdown);
    assert_eq!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::FolderDropdown { highlighted: 0 })
    );
    let _ = state.view();

    let key_up = map_floating_menu_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::ArrowUp),
            modified_key: Key::Named(Named::ArrowUp),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowUp),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(key_up, Some(Message::FloatingMenuMove(-1))));
    let _ = state.update(key_up.unwrap());
    assert_eq!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::FolderDropdown { highlighted: 5 })
    );

    let key_enter = map_floating_menu_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            modified_key: Key::Named(Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(key_enter, Some(Message::FloatingMenuActivate)));
    let _ = state.update(key_enter.unwrap());
    assert_eq!(state.mailbox.folder, StandardFolder::Junk);
    assert_eq!(state.mailbox.floating_menu, None);
    assert_eq!(state.restored_focus, Some(FocusTarget::FolderTrigger));

    // Activating restored focus re-opens Folder Dropdown.
    let _ = state.update(Message::ActivateRestoredFocus);
    assert!(matches!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::FolderDropdown { .. })
    ));

    // Opening Account Popover closes Folder Dropdown (mutually exclusive).
    let _ = state.update(Message::ToggleAccountPopover);
    assert_eq!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::AccountPopover { highlighted: 0 })
    );
    let _ = state.view();

    // ArrowDown moves to item 1 (acct1), Space selects acct1 and restores AccountTrigger focus.
    let _ = state.update(Message::FloatingMenuMove(1));
    assert_eq!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::AccountPopover { highlighted: 1 })
    );
    let _ = state.update(Message::FloatingMenuActivate);
    assert_eq!(state.mailbox.scope, MailboxScope::Account(acct1_id.clone()));
    assert_eq!(state.mailbox.floating_menu, None);
    assert_eq!(state.restored_focus, Some(FocusTarget::AccountTrigger));

    // Esc closes an open popover and restores trigger focus.
    let _ = state.update(Message::ToggleAccountPopover);
    let key_esc = map_floating_menu_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Escape),
            modified_key: Key::Named(Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(key_esc, Some(Message::CloseFloatingMenu)));
    let _ = state.update(key_esc.unwrap());
    assert_eq!(state.mailbox.floating_menu, None);
    assert_eq!(state.restored_focus, Some(FocusTarget::AccountTrigger));

    // Modal open blocks opening floating menus.
    state.modal = Some(ConfirmationModal::for_remove_account(
        mail_core::domain::AccountRemovalInspection {
            account_id: acct1_id,
            display_name: String::from("Work"),
            unsent_drafts_count: 0,
            pending_outbox_count: 0,
        },
    ));
    let _ = state.update(Message::ToggleFolderDropdown);
    let _ = state.update(Message::ToggleAccountPopover);
    assert_eq!(state.mailbox.floating_menu, None);

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn empty_states_single_compose_cta_and_account_removal_fallback() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-empty-fallback", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let mut acct1 = dummy_account();
    acct1.display_name = String::from("Work");
    acct1.initial_sync_completed = false;
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Personal");
    acct2.initial_sync_completed = true;
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();
    snap.accounts = vec![acct1, acct2];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;

    // (a) Initial sync still running on acct1 -> skeleton active, All Clear hidden, navigation unblocked.
    assert!(state.is_initial_sync_skeleton_active());
    assert!(!state.is_all_clear_visible());
    let _ = state.view();
    let _ = state.update(Message::ToggleFolderDropdown);
    assert!(state.mailbox.floating_menu.is_some());
    let _ = state.update(Message::CloseFloatingMenu);

    // Complete initial sync -> empty Inbox shows All Clear (owning the single primary Compose CTA).
    let _ = state.update(Message::CoreControl(CoreEvent::InitialSyncCompleted(
        acct1_id.clone(),
    )));
    assert!(!state.is_initial_sync_skeleton_active());
    assert!(state.is_all_clear_visible());
    let _ = state.view();

    // Compose pill opens the full-width Composer immediately (blank draft create is async).
    let _ = state.update(Message::ComposeRequested);
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert!(state.composer.is_some());
    let _ = state.view();
    state.composer = None;
    state.surface = ActiveSurface::MailboxList;

    // (c) Empty Sent / Drafts / Archive / Trash / Junk -> muted Empty (All Clear false).
    for folder in [
        StandardFolder::Sent,
        StandardFolder::Drafts,
        StandardFolder::Archive,
        StandardFolder::Trash,
        StandardFolder::Junk,
    ] {
        let _ = state.update(Message::SelectFolder(folder));
        state.mailbox.page_loaded = true;
        assert!(!state.is_all_clear_visible());
        assert!(!state.is_initial_sync_skeleton_active());
        let _ = state.view();
    }

    // Populated thread list renders flat 2-line rows cleanly.
    let _ = state.update(Message::SelectFolder(StandardFolder::Inbox));
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![ThreadListRow {
            thread_id: ThreadId::new_v7(),
            account_id: acct1_id.clone(),
            account_display_name: String::from("Work"),
            sender_name: String::from("Alice"),
            sender_address: String::from("alice@work.test"),
            subject: String::from("Status"),
            snippet: String::from("Ready to ship"),
            latest_message_at: String::from("2026-12-03T10:00:00Z"),
            latest_message_at_ms: 1_700_000_000_000,
            is_unread: true,
            is_starred: true,
            has_attachments: true,
            message_count: 3,
        }],
    };
    assert!(!state.is_all_clear_visible());
    let _ = state.view();

    // Switch to acct1, open popover, then remove acct1 -> falls back cleanly to AllMailboxes & closes menu.
    let _ = state.update(Message::SelectMailboxScope(MailboxScope::Account(
        acct1_id.clone(),
    )));
    let _ = state.update(Message::ToggleAccountPopover);
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct1_id)));
    assert_eq!(state.mailbox.scope, MailboxScope::AllMailboxes);
    assert_eq!(state.mailbox.floating_menu, None);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    // Remove final account -> falls back cleanly to Onboarding Welcome.
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct2_id)));
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(state.mailbox.floating_menu, None);

    // SyncStatusChanged with ManualPaused never traps user in skeleton.
    let mut manual_acct = dummy_account();
    manual_acct.initial_sync_completed = false;
    let manual_id = manual_acct.account_id.clone();
    state.snapshot.accounts.push(manual_acct);
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.sync_statuses.insert(
        manual_id.clone(),
        SyncStatus {
            account_id: manual_id,
            connectivity: SyncConnectivity::ManualPaused,
            pending_ops_count: 0,
            initial_sync_completed: false,
            missing_credentials: false,
        },
    );
    assert!(!state.is_initial_sync_skeleton_active());

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn format_row_timestamp_handles_non_ascii_safely() {
    assert_eq!(format_row_timestamp("2026-12-03T10:00:00Z"), "Dec 3");
    // Multi-byte UTF-8 where byte index 10 is ASCII 'T' must not panic on char boundaries.
    let non_ascii = "€€€aT00:00:00Z!!";
    assert_eq!(non_ascii.as_bytes()[10], b'T');
    assert_eq!(format_row_timestamp(non_ascii), non_ascii);
}

#[test]
fn thread_page_counts_resize_refetch_snapshot_pruning_and_popover_add_account() {
    use mail_core::domain::{AccountUnreadCount, FolderCounts};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-review-fixes", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let mut acct1 = dummy_account();
    acct1.display_name = String::from("Work");
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Personal");
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();
    snap.accounts = vec![acct1.clone(), acct2.clone()];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap.clone());

    // 1. ThreadPageLoaded & MailboxCountsLoaded: stale seq dropped, current seq applied, Err sets page_loaded = true, shutdown ignored.
    let cur_page_seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        cur_page_seq.saturating_sub(1),
        Ok(ThreadListPage {
            total_count: 99,
            unread_count: 0,
            offset: 0,
            rows: Vec::new(),
        }),
    ));
    assert_eq!(state.mailbox.page.total_count, 0);

    let _ = state.update(Message::ThreadPageLoaded(
        cur_page_seq,
        Err(String::from("Read failed")),
    ));
    assert!(state.mailbox.page_loaded);
    assert_eq!(state.error_banner.as_deref(), Some("Read failed"));

    let _ = state.update(Message::ThreadPageLoaded(
        cur_page_seq,
        Ok(ThreadListPage {
            total_count: 50,
            unread_count: 1,
            offset: 0,
            rows: vec![ThreadListRow {
                thread_id: ThreadId::new_v7(),
                account_id: acct1_id.clone(),
                account_display_name: String::from("Work"),
                sender_name: String::from("Alice"),
                sender_address: String::from("alice@work.test"),
                subject: String::from("Hi"),
                snippet: String::from("Body"),
                latest_message_at: String::from("2026-12-03T10:00:00Z"),
                latest_message_at_ms: 1_000,
                is_unread: true,
                is_starred: false,
                has_attachments: false,
                message_count: 1,
            }],
        }),
    ));
    assert_eq!(state.mailbox.page.total_count, 50);

    let cur_counts_seq = state.mailbox.counts_seq;
    let _ = state.update(Message::MailboxCountsLoaded(
        cur_counts_seq.saturating_sub(1),
        Ok((
            FolderCounts {
                inbox: 77,
                ..Default::default()
            },
            Vec::new(),
        )),
    ));
    assert_eq!(state.mailbox.folder_counts.inbox, 0);
    let _ = state.update(Message::MailboxCountsLoaded(
        cur_counts_seq,
        Ok((
            FolderCounts {
                inbox: 5,
                sent: 2,
                ..Default::default()
            },
            vec![
                AccountUnreadCount {
                    account_id: acct1_id.clone(),
                    unread_threads: 3,
                },
                AccountUnreadCount {
                    account_id: acct2_id.clone(),
                    unread_threads: 4,
                },
            ],
        )),
    ));
    assert_eq!(state.mailbox.folder_counts.inbox, 5);
    assert_eq!(state.mailbox.account_unread_counts.get(&acct1_id), Some(&3));
    assert_eq!(state.mailbox.account_unread_counts.get(&acct2_id), Some(&4));

    // Shutdown guard drops late page/counts results.
    state.shutting_down = true;
    let _ = state.update(Message::ThreadPageLoaded(
        cur_page_seq + 10,
        Ok(ThreadListPage::default()),
    ));
    assert_eq!(state.mailbox.page.total_count, 50);
    state.shutting_down = false;

    // 2. Discrete pagination: WindowResized does not refetch; MailboxNextPage advances page & increments page_seq.
    let seq_before_resize = state.mailbox.page_seq;
    let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 1200.0)));
    assert_eq!(state.mailbox.page_seq, seq_before_resize);
    let _ = state.update(Message::MailboxNextPage);
    assert_eq!(state.mailbox.current_page, 1);
    assert!(state.mailbox.page_seq > seq_before_resize);
    assert!(state.mailbox.page_loading);

    // Offline connectivity clears initial-sync skeleton.
    let mut offline_acct = dummy_account();
    offline_acct.initial_sync_completed = false;
    let offline_id = offline_acct.account_id.clone();
    state.snapshot.accounts = vec![offline_acct];
    state.mailbox.page = ThreadListPage::default();
    state.mailbox.page_loaded = true;
    state.sync_statuses.insert(
        offline_id.clone(),
        SyncStatus {
            account_id: offline_id,
            connectivity: SyncConnectivity::Offline,
            pending_ops_count: 0,
            initial_sync_completed: false,
            missing_credentials: false,
        },
    );
    assert!(!state.is_initial_sync_skeleton_active());

    // 3. SnapshotLoaded: removing a non-scoped account closes AccountPopover & prunes unread counts;
    //    removing the scoped account also falls back to AllMailboxes.
    state.snapshot = snap.clone();
    state.mailbox.scope = MailboxScope::Account(acct1_id.clone());
    let _ = state.update(Message::ToggleAccountPopover);
    assert!(matches!(
        state.mailbox.floating_menu,
        Some(FloatingMenu::AccountPopover { .. })
    ));

    let mut snap_only_1 = snap.clone();
    snap_only_1.accounts = vec![acct1.clone()];
    let snap_seq = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(snap_only_1)));
    assert_eq!(state.mailbox.floating_menu, None);
    assert!(!state.mailbox.account_unread_counts.contains_key(&acct2_id));
    assert_eq!(state.mailbox.scope, MailboxScope::Account(acct1_id.clone()));

    let mut snap_only_2 = snap.clone();
    snap_only_2.accounts = vec![acct2.clone()];
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(snap_only_2)));
    assert_eq!(state.mailbox.scope, MailboxScope::AllMailboxes);

    // 4. + Add from AccountPopover (pointer & keyboard) opens Onboarding Provider at 1/4;
    // Back on Provider returns to Inbox with nothing saved.
    let _ = state.update(Message::AccountPopoverAddAccount);
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert!(state.onboarding.as_ref().is_some_and(|session| {
        session.mode == crate::app::onboarding::SessionMode::AddAccount
            && session.step == crate::app::onboarding::Step::Provider
            && session.step_index() == 1
            && session.total() == 4
    }));
    let _ = state.update(Message::OnboardingBack);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.onboarding.is_none());

    let _ = state.update(Message::ToggleAccountPopover);
    // Accounts len is 1 -> items: [All (0), acct2 (1), + Add (2)].
    let _ = state.update(Message::FloatingMenuMove(2));
    let _ = state.update(Message::FloatingMenuActivate);
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    let _ = state.update(Message::OnboardingBack);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn live_sync_events_logo_scroll_and_stale_scope_or_empty_reset_guards() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("ui-mailbox-live-guards", Ok(()), Ok(())));
    let mut acct = dummy_account();
    acct.initial_sync_completed = false;
    let acct_id = acct.account_id.clone();

    let mut snap = rt.block_on(core.snapshot()).expect("snapshot");
    snap.accounts = vec![acct];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap.clone());
    state.mailbox.page_loaded = true;
    assert!(state.is_initial_sync_skeleton_active());

    // 1. SyncStatusChanged with initial_sync_completed: true flips account flag, clears skeleton,
    //    reloads mailbox data, and duplicate true does not re-trigger reload.
    let page_seq_0 = state.mailbox.page_seq;
    let counts_seq_0 = state.mailbox.counts_seq;
    let done_status = SyncStatus {
        account_id: acct_id.clone(),
        connectivity: SyncConnectivity::Online,
        pending_ops_count: 0,
        initial_sync_completed: true,
        missing_credentials: false,
    };
    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        done_status.clone(),
    )));
    assert!(state.snapshot.accounts[0].initial_sync_completed);
    assert!(!state.is_initial_sync_skeleton_active());
    assert!(state.mailbox.page_seq > page_seq_0);
    assert!(state.mailbox.counts_seq > counts_seq_0);

    let page_seq_after_first = state.mailbox.page_seq;
    let counts_seq_after_first = state.mailbox.counts_seq;
    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        done_status,
    )));
    assert_eq!(state.mailbox.page_seq, page_seq_after_first);
    assert_eq!(state.mailbox.counts_seq, counts_seq_after_first);

    // 2. MailboxUpdated & ThreadMerged reload mailbox data without reloading snapshot,
    //    and are ignored while shutting_down == true.
    let snap_seq_before = state.snapshot_seq;
    let p_before = state.mailbox.page_seq;
    let c_before = state.mailbox.counts_seq;
    let _ = state.update(Message::CoreRefresh(RefreshSignal::MailboxUpdated(
        acct_id.clone(),
    )));
    assert_eq!(state.snapshot_seq, snap_seq_before);
    assert!(state.mailbox.page_seq > p_before);
    assert!(state.mailbox.counts_seq > c_before);

    let p_before_merge = state.mailbox.page_seq;
    let c_before_merge = state.mailbox.counts_seq;
    let _ = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: acct_id.clone(),
        surviving_thread_id: ThreadId::new_v7(),
        merged_thread_ids: vec![ThreadId::new_v7()],
    }));
    assert_eq!(state.snapshot_seq, snap_seq_before);
    assert!(state.mailbox.page_seq > p_before_merge);
    assert!(state.mailbox.counts_seq > c_before_merge);

    state.shutting_down = true;
    let p_shut = state.mailbox.page_seq;
    let c_shut = state.mailbox.counts_seq;
    let _ = state.update(Message::CoreRefresh(RefreshSignal::MailboxUpdated(
        acct_id.clone(),
    )));
    let _ = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: acct_id,
        surviving_thread_id: ThreadId::new_v7(),
        merged_thread_ids: vec![],
    }));
    assert_eq!(state.mailbox.page_seq, p_shut);
    assert_eq!(state.mailbox.counts_seq, c_shut);
    state.shutting_down = false;

    // 3. LogoScrollToTop closes floating menu, resets scroll_offset_y, and refetches only if offset > 0.
    state.mailbox.floating_menu = Some(FloatingMenu::FolderDropdown { highlighted: 1 });
    state.mailbox.scroll_offset_y = 640.0;
    state.mailbox.page.offset = 10;
    let p_before_logo = state.mailbox.page_seq;
    let _ = state.update(Message::LogoScrollToTop);
    assert_eq!(state.mailbox.floating_menu, None);
    assert_eq!(state.mailbox.scroll_offset_y, 0.0);
    assert!(state.mailbox.page_seq > p_before_logo);

    state.mailbox.page.offset = 0;
    let p_at_top = state.mailbox.page_seq;
    let _ = state.update(Message::LogoScrollToTop);
    assert_eq!(state.mailbox.page_seq, p_at_top);

    // 4. SelectMailboxScope for a removed AccountId normalizes to AllMailboxes.
    let removed_id = mail_core::domain::AccountId::new_v7();
    let _ = state.update(Message::SelectMailboxScope(MailboxScope::Account(
        removed_id,
    )));
    assert_eq!(state.mailbox.scope, MailboxScope::AllMailboxes);

    // 5. Removing the last account clears active filters/search and bumps page_seq/counts_seq so in-flight responses are ignored.
    let _ = state.update(Message::SearchQueryChanged(String::from("invoice")));
    let _ = state.update(Message::ToggleUnreadFilter);
    let _ = state.update(Message::ToggleStarredFilter);
    assert!(state.mailbox.has_active_filters());
    let inflight_page_seq = state.mailbox.page_seq;
    let inflight_counts_seq = state.mailbox.counts_seq;
    let mut empty_snap = snap;
    empty_snap.accounts.clear();
    let snap_seq = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(empty_snap)));
    assert!(state.mailbox.search_query.is_empty());
    assert!(!state.mailbox.unread_only);
    assert!(!state.mailbox.starred_only);
    assert!(!state.mailbox.has_active_filters());
    let _ = state.update(Message::ThreadPageLoaded(
        inflight_page_seq,
        Ok(ThreadListPage {
            total_count: 9,
            unread_count: 0,
            offset: 0,
            rows: vec![],
        }),
    ));
    let _ = state.update(Message::MailboxCountsLoaded(
        inflight_counts_seq,
        Ok((
            mail_core::domain::FolderCounts {
                inbox: 9,
                ..Default::default()
            },
            vec![],
        )),
    ));
    assert_eq!(state.mailbox.page.total_count, 0);
    assert_eq!(state.mailbox.folder_counts.inbox, 0);
    assert!(!state.mailbox.page_loaded);

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn offline_banner_is_scoped_counts_pending_ops_and_hides_for_online_syncing_and_manual() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("ui-offline-banner", Ok(()), Ok(())));
    let work = dummy_account();
    let mut home = dummy_account();
    home.display_name = String::from("Home");
    let (work_id, home_id) = (work.account_id.clone(), home.account_id.clone());

    let mut snap = rt.block_on(core.snapshot()).expect("snapshot");
    snap.accounts = vec![work, home];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;

    let status = |id: &mail_core::domain::AccountId, connectivity, pending_ops_count, missing| {
        Message::CoreRefresh(RefreshSignal::SyncStatusChanged(SyncStatus {
            account_id: id.clone(),
            connectivity,
            pending_ops_count,
            initial_sync_completed: true,
            missing_credentials: missing,
        }))
    };

    assert_eq!(state.offline_banner_label(), None, "no status yet: hidden");
    let _ = state.view();

    // Offline with an empty queue shows the bare label (missing credentials counts as Offline).
    let _ = state.update(status(&work_id, SyncConnectivity::Offline, 0, true));
    assert_eq!(state.offline_banner_label().as_deref(), Some("Offline"));
    let _ = state.view();

    // A triage while offline re-emits the count: label updates without a sync.
    let _ = state.update(status(&work_id, SyncConnectivity::Offline, 2, false));
    assert_eq!(state.offline_banner_label().as_deref(), Some("Offline · 2"));
    let _ = state.view();

    // All sums only offline accounts; an online account with queued ops adds nothing.
    let _ = state.update(status(&home_id, SyncConnectivity::Online, 5, false));
    assert_eq!(state.offline_banner_label().as_deref(), Some("Offline · 2"));

    // Single-account scope of the online account hides the banner; the offline one shows it.
    state.mailbox.scope = MailboxScope::Account(home_id.clone());
    assert_eq!(state.offline_banner_label(), None);
    let _ = state.view();
    state.mailbox.scope = MailboxScope::Account(work_id.clone());
    assert_eq!(state.offline_banner_label().as_deref(), Some("Offline · 2"));

    // Syncing, Online, and ManualPaused never show the banner.
    for connectivity in [
        SyncConnectivity::Syncing,
        SyncConnectivity::Online,
        SyncConnectivity::ManualPaused,
    ] {
        let _ = state.update(status(&work_id, connectivity, 1, false));
        assert_eq!(
            state.offline_banner_label(),
            None,
            "{connectivity:?} hides the banner"
        );
    }
    state.mailbox.scope = MailboxScope::AllMailboxes;
    assert_eq!(state.offline_banner_label(), None);

    // Two offline accounts in All sum their queues.
    let _ = state.update(status(&work_id, SyncConnectivity::Offline, 1, false));
    let _ = state.update(status(&home_id, SyncConnectivity::Offline, 3, false));
    assert_eq!(state.offline_banner_label().as_deref(), Some("Offline · 4"));
    let _ = state.view();

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn select_drafts_folder_loads_local_draft_rows() {
    let (root, _paths, core, mut state) =
        super::composer::state_with_account("mailbox-select-drafts").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let draft_id = DraftId::new_v7();
    core.create_draft(draft_id.clone(), Some(account_id), DraftPrefill::Compose)
        .await
        .expect("draft");

    let task = state.update(Message::SelectFolder(StandardFolder::Drafts));
    let loaded = drive_output_skipping_actions(task).await;
    let _ = state.update(loaded);
    assert_eq!(state.mailbox.folder, StandardFolder::Drafts);
    assert!(state.mailbox.draft_page_loaded);
    assert_eq!(state.mailbox.draft_page.rows.len(), 1);
    assert_eq!(state.mailbox.draft_page.rows[0].draft_id, draft_id);

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn logo_scroll_to_top_reloads_the_draft_window_past_the_first_page() {
    let (root, _paths, core, mut state) =
        super::composer::state_with_account("mailbox-drafts-scroll-top").await;
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.draft_page = DraftListPage {
        total_count: 40,
        offset: 30,
        rows: Vec::new(),
    };

    let task = state.update(Message::LogoScrollToTop);
    assert!(
        task.units() > 1,
        "scroll to top must also reload the far draft window"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pagination_navigation_resets_clamping_and_back_preservation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-pagination-nav", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let row_id = ThreadId::new_v7();
    let sample_row = ThreadListRow {
        thread_id: row_id.clone(),
        account_id: acct_id.clone(),
        account_display_name: String::from("Work"),
        sender_name: String::from("Alice"),
        sender_address: String::from("alice@work.test"),
        subject: String::from("Paginated"),
        snippet: String::from("Snippet"),
        latest_message_at: String::from("2026-12-03T10:00:00Z"),
        latest_message_at_ms: 1_000,
        is_unread: false,
        is_starred: false,
        has_attachments: false,
        message_count: 1,
    };

    let seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        seq,
        Ok(ThreadListPage {
            total_count: 75,
            unread_count: 0,
            offset: 0,
            rows: vec![sample_row.clone()],
        }),
    ));
    assert_eq!(state.mailbox.current_page, 0);
    assert!(!state.mailbox.page_loading);

    let page_down = map_mailbox_row_key_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::PageDown),
            modified_key: Key::Named(Named::PageDown),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::PageDown),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(page_down, Some(Message::MailboxNextPage)));
    let page_up = map_mailbox_row_key_event(
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::PageUp),
            modified_key: Key::Named(Named::PageUp),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::PageUp),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        event::Status::Ignored,
        window::Id::unique(),
    );
    assert!(matches!(page_up, Some(Message::MailboxPrevPage)));

    state.mailbox.scroll_offset_y = 240.0;
    state.mailbox.hovered_thread = Some(row_id.clone());
    state.mailbox.focused_thread_row = Some(row_id.clone());
    let _ = state.update(Message::MailboxGoToPage(2));
    assert_eq!(state.mailbox.current_page, 2);
    assert_eq!(state.mailbox.scroll_offset_y, 0.0);
    assert_eq!(state.mailbox.hovered_thread, None);
    assert_eq!(state.mailbox.focused_thread_row, None);
    assert_eq!(
        state.mailbox.current_query_window(),
        (50, MAILBOX_PAGE_SIZE)
    );

    for w in [640.0, 720.0, 1040.0, 1920.0] {
        let _ = state.update(Message::WindowResized(iced::Size::new(w, 720.0)));
        let _ = state.view();
    }

    state.mailbox.scroll_offset_y = 110.0;
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: row_id.clone(),
    });
    assert_eq!(state.surface, ActiveSurface::MessageView);
    let _ = state.update(Message::BackFromMessageView);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.mailbox.current_page, 2);
    assert_eq!(state.mailbox.scroll_offset_y, 110.0);

    let seq_before_clamp = state.mailbox.page_seq;
    let clamp_task = state.update(Message::ThreadPageLoaded(
        seq_before_clamp,
        Ok(ThreadListPage {
            total_count: 50,
            unread_count: 0,
            offset: 50,
            rows: Vec::new(),
        }),
    ));
    assert_eq!(state.mailbox.current_page, 1);
    assert!(
        state.mailbox.page_seq > seq_before_clamp,
        "clamped page must trigger reload of last valid page"
    );
    assert!(clamp_task.units() > 0);

    let _ = state.update(Message::ToggleUnreadFilter);
    assert_eq!(state.mailbox.current_page, 0);
    state.mailbox.current_page = 1;
    let _ = state.update(Message::SearchQueryChanged(String::from("invoice")));
    assert_eq!(state.mailbox.current_page, 0);
    state.mailbox.current_page = 1;
    let _ = state.update(Message::SelectFolder(StandardFolder::Archive));
    assert_eq!(state.mailbox.current_page, 0);

    let _ = state.update(Message::SelectFolder(StandardFolder::Drafts));
    state.mailbox.current_page = 2;
    let d_seq = state.mailbox.draft_page_seq;
    let _ = state.update(Message::DraftPageLoaded(
        d_seq,
        Ok(DraftListPage {
            total_count: 25,
            offset: 50,
            rows: Vec::new(),
        }),
    ));
    assert_eq!(state.mailbox.current_page, 0);
    assert!(state.mailbox.draft_page_seq > d_seq);

    // Cross-folder race guard: late DraftPageLoaded while viewing Inbox cannot clamp Inbox current_page.
    let stale_draft_seq = state.mailbox.draft_page_seq;
    let _ = state.update(Message::SelectFolder(StandardFolder::Inbox));
    let inbox_seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        inbox_seq,
        Ok(ThreadListPage {
            total_count: 75,
            unread_count: 0,
            offset: 0,
            rows: vec![sample_row.clone()],
        }),
    ));
    let _ = state.update(Message::MailboxGoToPage(2));
    assert_eq!(state.mailbox.current_page, 2);
    assert!(state.mailbox.page_loading);
    // Stale ThreadPageLoaded must keep page_loading == true.
    let _ = state.update(Message::ThreadPageLoaded(
        inbox_seq,
        Ok(ThreadListPage::default()),
    ));
    assert!(state.mailbox.page_loading);
    assert_eq!(state.mailbox.current_page, 2);
    // Late DraftPageLoaded with previous Drafts seq must be ignored in Inbox.
    let cross_task = state.update(Message::DraftPageLoaded(
        stale_draft_seq,
        Ok(DraftListPage {
            total_count: 1,
            offset: 0,
            rows: Vec::new(),
        }),
    ));
    assert_eq!(cross_task.units(), 0);
    assert_eq!(state.mailbox.current_page, 2);

    // Optimistic removal of the sole item on page 1 (26th item) clamps to page 0 and resets scroll.
    let page1_seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        page1_seq,
        Ok(ThreadListPage {
            total_count: 26,
            unread_count: 0,
            offset: 25,
            rows: vec![sample_row.clone()],
        }),
    ));
    state.mailbox.current_page = 1;
    state.mailbox.scroll_offset_y = 80.0;
    let clamped = state.remove_optimistic_row(&row_id);
    assert!(clamped);
    assert_eq!(state.mailbox.current_page, 0);
    assert_eq!(state.mailbox.scroll_offset_y, 0.0);
    let _ = state.view();

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn loading_and_sync_state_transitions_stop_cleanly_at_idle() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-loading-states", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let mut acct1 = dummy_account();
    acct1.initial_sync_completed = true;
    let mut acct2 = dummy_account();
    acct2.initial_sync_completed = true;
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();
    snap.accounts = vec![acct1, acct2];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    assert!(state.has_active_loading());
    let seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        seq,
        Ok(ThreadListPage::default()),
    ));
    assert!(
        !state.has_active_loading(),
        "idle mailbox must have 0 loading ticks"
    );

    let sync_task = state.update(Message::ManualSyncRequested);
    assert!(sync_task.units() > 0);
    assert!(state.manual_sync_pending);
    assert!(state.is_active_scope_syncing());
    assert!(state.has_active_loading());
    let _ = state.view();

    let dup = state.update(Message::ManualSyncRequested);
    assert_eq!(
        dup.units(),
        0,
        "duplicate manual sync while syncing must be ignored"
    );

    let _ = state.update(Message::ManualSyncCompleted(Err(String::from(
        "Network error",
    ))));
    assert!(!state.manual_sync_pending);
    assert!(!state.is_active_scope_syncing());
    assert!(!state.has_active_loading());
    assert_eq!(state.error_banner.as_deref(), Some("Network error"));

    state.mailbox.scope = MailboxScope::Account(acct1_id.clone());
    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        SyncStatus {
            account_id: acct2_id.clone(),
            connectivity: SyncConnectivity::Syncing,
            pending_ops_count: 0,
            initial_sync_completed: true,
            missing_credentials: false,
        },
    )));
    assert!(!state.is_active_scope_syncing());
    assert!(!state.has_active_loading());

    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        SyncStatus {
            account_id: acct1_id.clone(),
            connectivity: SyncConnectivity::Syncing,
            pending_ops_count: 0,
            initial_sync_completed: true,
            missing_credentials: false,
        },
    )));
    assert!(state.is_active_scope_syncing());
    assert!(state.has_active_loading());

    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        SyncStatus {
            account_id: acct1_id,
            connectivity: SyncConnectivity::Online,
            pending_ops_count: 0,
            initial_sync_completed: true,
            missing_credentials: false,
        },
    )));
    assert!(!state.is_active_scope_syncing());
    assert!(!state.has_active_loading());

    state.surface = ActiveSurface::SignIn;
    state.sign_in = crate::app::sign_in::SignInForm::for_edit(&state.snapshot.accounts[0]);
    state.sign_in.connecting = true;
    state.sign_in.servers_expanded = false;
    assert!(state.has_active_loading());
    let _ = state.update(Message::ToggleServers);
    assert!(
        !state.sign_in.servers_expanded,
        "ToggleServers must be blocked while connecting"
    );
    let _ = state.view();
    let sign_in_seq = state.sign_in_seq;
    let _ = state.update(Message::UpdateAccountCompleted(
        sign_in_seq,
        Err(String::from("Auth failed")),
    ));
    assert!(!state.sign_in.connecting);
    assert!(!state.has_active_loading());

    // Motion: the loading indicator is static; rendering it never needs an animation tick.
    let _ = state.view();

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}
