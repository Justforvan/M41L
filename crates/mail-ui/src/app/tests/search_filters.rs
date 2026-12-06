//! Unit tests for mailbox search query, quick-filter chips, Esc clearing, and core query execution.

use std::sync::Arc;

use iced::event;
use iced::futures::{StreamExt, stream};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::{Event, window};
use iced_runtime::futures::subscription;
use mail_core::domain::{ProviderKind, StandardFolder, ThreadListPage};
use mail_core::sync::ingest::{RawImapMessage, parse_imap_message};

use super::{boot_test_core, dummy_account};
use crate::app::{AppState, Message};

#[test]
fn search_filters_scope_line_esc_clear_and_reset_empty_state() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-search-filters", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let mut acct = dummy_account();
    acct.initial_sync_completed = true;
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 0,
        unread_count: 0,
        offset: 0,
        rows: Vec::new(),
    };
    assert!(state.is_all_clear_visible());
    assert!(!state.mailbox.has_active_filters());

    // Typing a query + toggling Unread and Starred activates filters and suppresses All Clear & skeleton.
    let _ = state.update(Message::SearchQueryChanged(String::from("foo")));
    let _ = state.update(Message::ToggleUnreadFilter);
    let _ = state.update(Message::ToggleStarredFilter);
    assert_eq!(state.mailbox.search_query, "foo");
    assert!(state.mailbox.unread_only);
    assert!(state.mailbox.starred_only);
    assert!(state.mailbox.has_active_search());
    assert!(state.mailbox.has_active_filters());
    assert!(!state.is_all_clear_visible());
    assert!(!state.is_initial_sync_skeleton_active());
    drop(state.view());

    // FloatingMenu open blocks Esc from clearing search query.
    let _ = state.update(Message::ToggleFolderDropdown);
    assert!(state.mailbox.floating_menu.is_some());
    let _ = state.update(Message::MailboxClearRowFocus);
    assert_eq!(state.mailbox.search_query, "foo");
    let _ = state.update(Message::CloseFloatingMenu);
    assert!(state.restored_focus.is_some());
    let _ = state.update(Message::ClearRestoredFocus);

    // Pressing Esc when no modal/menu/restored-focus is active routes through AppState::subscription() even when page.rows is empty.
    let win_id = window::Id::unique();
    let esc_event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(Named::Escape),
        modified_key: Key::Named(Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let sub_msgs = rt.block_on(async {
        let mut recipes = subscription::into_recipes(state.subscription());
        assert_eq!(
            recipes.len(),
            6,
            "Esc listener and loading tick must attach for in-flight non-empty search on empty rows"
        );
        let listener = recipes.pop().expect("keyboard listener recipe");
        let input = stream::iter([subscription::Event::Interaction {
            window: win_id,
            event: esc_event,
            status: event::Status::Ignored,
        }])
        .boxed();
        listener.stream(input).collect::<Vec<_>>().await
    });
    assert!(matches!(sub_msgs.as_slice(), [Message::MailboxClearRowFocus]));
    let _ = state.update(sub_msgs.into_iter().next().unwrap());
    assert!(state.mailbox.search_query.is_empty());
    assert!(state.mailbox.unread_only);
    assert!(state.mailbox.starred_only);
    assert!(state.mailbox.has_active_filters());
    assert!(!state.is_all_clear_visible());
    drop(state.view());

    // Re-type query, then Reset clears query + both chips; page_loaded resets so All Clear does not flash before reload finishes.
    let _ = state.update(Message::SearchQueryChanged(String::from("bar")));
    let _ = state.update(Message::ResetMailboxFilters);
    assert!(state.mailbox.search_query.is_empty());
    assert!(!state.mailbox.unread_only);
    assert!(!state.mailbox.starred_only);
    assert!(!state.mailbox.has_active_filters());
    assert!(!state.mailbox.page_loaded);
    assert!(!state.is_all_clear_visible());
    let page_seq = state.mailbox.page_seq;
    let _ = state.update(Message::ThreadPageLoaded(
        page_seq,
        Ok(ThreadListPage::default()),
    ));
    assert!(state.is_all_clear_visible());
    drop(state.view());

    // Whitespace-only query is not an active search, and ClearSearchQuery clears it + stale focus/menu.
    let _ = state.update(Message::SearchQueryChanged(String::from("   ")));
    assert!(!state.mailbox.has_active_search());
    assert!(!state.mailbox.has_active_filters());
    let _ = state.update(Message::ToggleFolderDropdown);
    assert!(state.mailbox.floating_menu.is_some());
    let _ = state.update(Message::ClearSearchQuery);
    assert!(state.mailbox.search_query.is_empty());
    assert!(state.mailbox.floating_menu.is_none());
    assert!(state.restored_focus.is_none());

    // Switching folder while a filter is active shows skeleton until page_loaded turns true.
    let _ = state.update(Message::ToggleUnreadFilter);
    let _ = state.update(Message::SelectFolder(StandardFolder::Archive));
    assert!(!state.mailbox.page_loaded);
    assert!(state.is_initial_sync_skeleton_active());

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn search_and_quick_filters_execute_core_queries_and_update_page() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-filter-exec", Ok(()), Ok(())));

    // Add one real account and seed 3 Inbox threads:
    // 1) unread + starred ("Alpha Invoice")
    // 2) read + starred ("Beta Receipt")
    // 3) unread + unstarred ("Gamma Invoice")
    let add_req = mail_core::domain::AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from("Work"),
        from_email: String::from("me@example.com"),
        imap_host: String::from("imap.example.com"),
        imap_port: 993,
        imap_tls_mode: mail_core::domain::TlsMode::ImplicitTls,
        imap_username: String::from("me@example.com"),
        imap_password: mail_core::credentials::SecretString::new("secret-pass"),
        smtp_host: String::from("smtp.example.com"),
        smtp_port: 465,
        smtp_tls_mode: mail_core::domain::TlsMode::ImplicitTls,
        smtp_username: String::from("me@example.com"),
        smtp_password: mail_core::credentials::SecretString::new("secret-pass"),
    };
    let acct = rt.block_on(core.add_account(add_req)).expect("add account");

    let seed_store = rt
        .block_on(mail_core::store::SqliteStore::open(paths))
        .expect("open seed store");
    let mk = |uid: u32, subject: &str, unread: bool, starred: bool, ts: i64| {
        let raw = format!(
            "From: Billing <billing@example.com>\r\nSubject: {subject}\r\nMessage-ID: <m{uid}@example.com>\r\n\r\nBody {subject}"
        )
        .into_bytes();
        parse_imap_message(
            &RawImapMessage {
                standard_folder: StandardFolder::Inbox,
                remote_folder_name: String::from("INBOX"),
                uidvalidity: 1,
                uid,
                internal_date_ms: Some(ts),
                size_bytes: raw.len() as u64,
                is_unread: unread,
                is_starred: starred,
                bodystructure_json: None,
                raw_bytes: raw,
                header_only: false,
            },
            ts,
        )
    };
    rt.block_on(seed_store.ingest_parsed_messages(
        &acct.account_id,
        vec![
            mk(1, "Alpha Invoice", true, true, 1000),
            mk(2, "Beta Receipt", false, true, 2000),
            mk(3, "Gamma Invoice", true, false, 3000),
        ],
    ))
    .expect("ingest");
    rt.block_on(seed_store.shutdown()).expect("seed shutdown");

    let snap = rt.block_on(core.snapshot()).expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.mailbox.viewport_height = 1600.0;

    let run_and_apply = |st: &mut AppState, task: iced::Task<Message>| {
        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            return;
        };
        let msgs: Vec<Message> = rt.block_on(async {
            let mut out = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(m) = action {
                    out.push(m);
                }
            }
            out
        });
        for m in msgs {
            let _ = st.update(m);
        }
    };

    // 1. Search "Invoice" -> 2 threads (Gamma, Alpha), unread_count = 2.
    let t = state.update(Message::SearchQueryChanged(String::from("Invoice")));
    run_and_apply(&mut state, t);
    assert_eq!(state.mailbox.page.total_count, 2);
    assert_eq!(state.mailbox.page.unread_count, 2);

    // 2. Toggle Starred while searching "Invoice" -> 1 thread ("Alpha Invoice").
    let t = state.update(Message::ToggleStarredFilter);
    run_and_apply(&mut state, t);
    assert_eq!(state.mailbox.page.total_count, 1);
    assert_eq!(state.mailbox.page.rows[0].subject, "Alpha Invoice");

    // 3. Discrete pagination window stays fixed at MAILBOX_PAGE_SIZE (25) regardless of viewport height.
    assert_eq!(
        state.mailbox.current_query_window(),
        (0, crate::app::mailbox_list::MAILBOX_PAGE_SIZE)
    );

    // 4. Reset filters -> all 3 threads returned, unread_count = 2.
    let t = state.update(Message::ResetMailboxFilters);
    run_and_apply(&mut state, t);
    assert_eq!(state.mailbox.page.total_count, 3);
    assert_eq!(state.mailbox.page.unread_count, 2);

    // 5. Toggle Unread -> 2 threads (Gamma, Alpha).
    let t = state.update(Message::ToggleUnreadFilter);
    run_and_apply(&mut state, t);
    assert_eq!(state.mailbox.page.total_count, 2);
    assert_eq!(state.mailbox.page.unread_count, 2);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}
