//! Unit tests for Story 2.2 `MailboxList` virtualization, floating menus, empty states, and fallback.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::window;
use mail_core::domain::{
    MailboxScope, StandardFolder, SyncConnectivity, SyncStatus, ThreadId, ThreadListPage,
    ThreadListRow,
};
use mail_core::service::{CoreEvent, RefreshSignal};

use super::{boot_test_core, dummy_account};
use crate::app::mailbox_list::{
    FloatingMenu, VIRTUAL_OVERSCAN_ROWS, compute_virtual_window, format_row_timestamp,
    map_floating_menu_event,
};
use crate::app::modal::{ConfirmationModal, FocusTarget};
use crate::app::{ActiveSurface, AppState, Message};
use crate::theme::tokens;

#[test]
fn compute_virtual_window_slices_10k_rows_and_clamps_when_shrinking() {
    let win = compute_virtual_window(320_000.0, 720.0, 10_000, VIRTUAL_OVERSCAN_ROWS);
    let stride = tokens::THREAD_ROW_STRIDE;
    let first_visible = (320_000.0_f32 / stride).floor() as u64;
    assert_eq!(win.offset, first_visible - VIRTUAL_OVERSCAN_ROWS);
    assert!(win.limit >= 20);
    assert!((win.top_spacer_px - (win.offset as f32) * stride).abs() < 1e-3);
    let expected_bottom = ((10_000 - (win.offset + win.limit)) as f32) * stride;
    assert!((win.bottom_spacer_px - expected_bottom).abs() < 1e-3);

    // Total shrinks below previous scroll offset -> clamps to tail cleanly.
    let shrunk = compute_virtual_window(320_000.0, 720.0, 12, VIRTUAL_OVERSCAN_ROWS);
    assert_eq!(shrunk.offset, 0);
    assert_eq!(shrunk.limit, 12);
    assert_eq!(shrunk.top_spacer_px, 0.0);
    assert_eq!(shrunk.bottom_spacer_px, 0.0);

    // Empty list -> zero spacers.
    let empty = compute_virtual_window(1_000.0, 720.0, 0, VIRTUAL_OVERSCAN_ROWS);
    assert_eq!(empty.offset, 0);
    assert_eq!(empty.limit, 0);
    assert_eq!(empty.top_spacer_px, 0.0);

    // Huge finite viewport height saturates cleanly without overflow panic.
    let huge = compute_virtual_window(0.0, f32::MAX, 50, VIRTUAL_OVERSCAN_ROWS);
    assert_eq!(huge.offset, 0);
    assert_eq!(huge.limit, 50);
    assert_eq!(empty.bottom_spacer_px, 0.0);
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

    // Compose pill gives honest inline feedback and dismisses cleanly.
    let _ = state.update(Message::ComposeRequested);
    assert!(state.mailbox.compose_notice.is_some());
    let _ = state.view();
    let _ = state.update(Message::DismissComposeNotice);
    assert!(state.mailbox.compose_notice.is_none());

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

    // Remove final account -> falls back cleanly to SignIn.
    let _ = state.update(Message::CoreControl(CoreEvent::AccountRemoved(acct2_id)));
    assert_eq!(state.surface, ActiveSurface::SignIn);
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
        Ok((FolderCounts { inbox: 77, ..Default::default() }, Vec::new())),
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

    // 2. needs_window_fetch & WindowResized triggers refetch (increments page_seq).
    assert!(state.mailbox.needs_window_fetch());
    let seq_before_resize = state.mailbox.page_seq;
    let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 1200.0)));
    assert!(state.mailbox.page_seq > seq_before_resize);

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

    // 4. + Add from AccountPopover (pointer & keyboard) returns to MailboxList on cancel and completion.
    let _ = state.update(Message::AccountPopoverAddAccount);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    let _ = state.update(Message::CancelSignIn);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    let _ = state.update(Message::ToggleAccountPopover);
    // Accounts len is 1 -> items: [All (0), acct2 (1), + Add (2)].
    let _ = state.update(Message::FloatingMenuMove(2));
    let _ = state.update(Message::FloatingMenuActivate);
    assert_eq!(state.surface, ActiveSurface::SignIn);
    let add_seq = state.sign_in_seq;
    let _ = state.update(Message::AddAccountCompleted(add_seq, Ok(acct1)));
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

    // 5. Removing the last account bumps page_seq/counts_seq so in-flight responses are ignored.
    let inflight_page_seq = state.mailbox.page_seq;
    let inflight_counts_seq = state.mailbox.counts_seq;
    let mut empty_snap = snap;
    empty_snap.accounts.clear();
    let snap_seq = state.snapshot_seq;
    let _ = state.update(Message::SnapshotLoaded(snap_seq, Ok(empty_snap)));
    let _ = state.update(Message::ThreadPageLoaded(
        inflight_page_seq,
        Ok(ThreadListPage {
            total_count: 9,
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
fn thread_row_hover_keyboard_focus_parity_and_folder_triage_controls() {
    use crate::app::mailbox_list::{
        RowTriageControl, map_mailbox_row_key_event, triage_controls_for_folder,
    };
    use mail_core::domain::ThreadTriageAction;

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
    assert!(!state.mailbox.page.rows[0].is_unread, "optimistic SetRead(true)");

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
    use mail_core::domain::{ThreadTriageAction, TriageOutcome};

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
    use mail_core::domain::{ThreadTriageAction, TriageOutcome};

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
        acct_id,
        tid_a,
        ThreadTriageAction::SetRead(true),
    ));
    assert_eq!(blocked_triage.units(), 0);
    assert_eq!(state.mailbox.in_flight_triage, 0);

    core.shutdown().await.expect("shutdown");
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
        assert_eq!(state.offline_banner_label(), None, "{connectivity:?} hides the banner");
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
