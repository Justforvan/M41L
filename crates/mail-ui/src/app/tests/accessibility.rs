//! Story 5.2 matrix: responsive tokens, surface focus traversal, layered Esc, IME, static motion.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{self, Key, Location, Modifiers, key::Named};
use iced::mouse;
use iced::window;
use mail_core::domain::{
    MessageBodyState, MessageId, ProviderKind, StandardFolder, ThreadDetail, ThreadId,
    ThreadListPage, ThreadListRow, ThreadMessageDetail,
};

use iced::widget::button;

use super::{boot_test_core, dummy_account, drive_all_tasks};
use crate::app::focus::{
    MailboxFocus, MessageViewFocus, PreferencesFocus, SignInFocus, SurfaceFocus,
};
use crate::app::mailbox_list::{RowTriageControl, filter_chip_style, row_column_split};
use crate::app::preferences::preferences_folder_grid_columns;
use crate::app::sign_in::SignInForm;
use crate::app::view::titlebar_caption_labels;
use crate::app::widgets::{focus_ring_style, icon_button_style, preset_button_style};
use crate::app::{ActiveSurface, AppState, Message};
use crate::theme::tokens;

fn key_event(key: Key, shift: bool) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: Location::Standard,
        modifiers: if shift {
            Modifiers::SHIFT
        } else {
            Modifiers::empty()
        },
        text: None,
        repeat: false,
    })
}

fn sample_row(account_id: &mail_core::domain::AccountId) -> ThreadListRow {
    ThreadListRow {
        thread_id: ThreadId::new_v7(),
        account_id: account_id.clone(),
        account_display_name: String::from("Personal"),
        sender_name: String::from("Alice"),
        sender_address: String::from("alice@example.com"),
        subject: String::from("A long subject that must clip to one line"),
        snippet: String::from(
            "A very long snippet that would overflow the right triage lane if it ever wrapped",
        ),
        latest_message_at: String::from("2026-01-02T03:04:05Z"),
        latest_message_at_ms: 0,
        is_unread: true,
        is_starred: false,
        has_attachments: false,
        message_count: 1,
    }
}

fn sample_detail(account_id: &mail_core::domain::AccountId) -> ThreadDetail {
    let thread_id = ThreadId::new_v7();
    ThreadDetail {
        thread_id,
        account_id: account_id.clone(),
        account_display_name: String::from("Personal"),
        subject: String::from("Hello"),
        is_unread: false,
        is_starred: false,
        messages: vec![ThreadMessageDetail {
            message_id: MessageId::new_v7(),
            account_id: account_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Alice"),
            from_address: String::from("alice@example.com"),
            to_addresses: vec![String::from("me@example.com")],
            cc_addresses: Vec::new(),
            subject: String::from("Hello"),
            snippet: String::from("Hi"),
            received_at: String::from("2026-01-02T03:04:05Z"),
            received_at_ms: 0,
            is_unread: false,
            is_starred: false,
            has_attachments: false,
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Hi"),
            raw_plain: None,
            raw_html: None,
            attachments: Vec::new(),
        }],
    }
}

#[test]
fn folder_grid_and_hit_target_contract_matches_the_v1_floor() {
    assert_eq!(preferences_folder_grid_columns(640.0), 2);
    assert_eq!(preferences_folder_grid_columns(899.0), 2);
    assert_eq!(preferences_folder_grid_columns(900.0), 4);
    assert_eq!(preferences_folder_grid_columns(1400.0), 4);

    // Four 44px triage controls plus spacing and the strip padding fit the 3:2 narrow lane.
    assert_eq!(row_column_split(640.0), (3, 2));
    assert_eq!(row_column_split(720.0), (3, 2));
    assert_eq!(row_column_split(tokens::NARROW_TRIAGE_MAX), (3, 2));
    assert_eq!(row_column_split(tokens::NARROW_TRIAGE_MAX + 1.0), (3, 1));
    assert_eq!(row_column_split(1400.0), (3, 1));
    // Four 38px desktop triage buttons plus spacing still fit the widened 3:2 lane at 764px.
    let content_width = 764.0 - 2.0 * tokens::fluid_gutter_x(764.0) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let boundary_lane = band_width * 2.0 / 5.0;
    let desktop_needed = 4.0 * tokens::ICON_BUTTON_SIZE + 3.0 * tokens::SPACE_1 + 2.0 * tokens::SPACE_1;
    assert!(
        boundary_lane >= desktop_needed,
        "764px lane {boundary_lane} must fit {desktop_needed}"
    );
    let content_width = 640.0 - 2.0 * tokens::fluid_gutter_x(640.0) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let narrow_lane = band_width * 2.0 / 5.0;
    let needed = 4.0 * tokens::MIN_TAP_TARGET + 3.0 * tokens::SPACE_1 + 2.0 * tokens::SPACE_1;
    assert!(
        narrow_lane >= needed,
        "narrow triage lane {narrow_lane} must fit {needed}"
    );
    // The 3:1 lane is tightest at its first width (765px) and must still fit four 38px buttons.
    let narrowest_3_to_1 = tokens::NARROW_TRIAGE_MAX + 1.0;
    let content_width =
        narrowest_3_to_1 - 2.0 * tokens::fluid_gutter_x(narrowest_3_to_1) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let quarter_lane = band_width / 4.0;
    assert!(
        quarter_lane >= desktop_needed,
        "765px 3:1 lane {quarter_lane} must fit {desktop_needed}"
    );

    assert_eq!(tokens::title_bar_height(640.0), 44.0);
    assert_eq!(tokens::control_height(640.0), 44.0);
    assert_eq!(tokens::tap_height(640.0), iced::Length::Fixed(44.0));
    assert_eq!(
        tokens::tap_padding(640.0, 8.0, tokens::BODY_MD.line_height.0),
        11.0
    );
    assert_eq!(tokens::html_image_max_width(640.0), 552.0);
}

#[test]
fn caption_buttons_have_tooltips_and_loading_bar_is_static() {
    assert_eq!(
        titlebar_caption_labels(false),
        ("Minimize", "Maximize", "Close")
    );
    assert_eq!(
        titlebar_caption_labels(true),
        ("Minimize", "Restore", "Close")
    );
    assert_eq!(tokens::LOADING_BAR_HEIGHT, 2.0);
}

#[test]
fn all_six_surfaces_render_at_640_without_panicking() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-view-640", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));

    // Sign In (initial and add-account modes).
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::new();
    let _ = state.view();
    state.sign_in.servers_expanded = true;
    let _ = state.view();

    // Mailbox list with a row, then the All Clear empty state.
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![sample_row(&account_id)],
    };
    let _ = state.view();
    state.mailbox.page = ThreadListPage::default();
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::EmptySync));
    let _ = state.view();
    state.surface_focus = None;

    // Message View with a cached plain-text message.
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    state.surface = ActiveSurface::MessageView;
    let _ = state.view();

    // New Message composer.
    let _ = state.open_composer(Some(account_id.clone()), mail_core::domain::DraftPrefill::Compose);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let _ = state.view();

    // Preferences with an expanded identity disclosure.
    state.surface = ActiveSurface::Preferences;
    state.expanded_identities.insert(account_id.clone());
    state.selected_folders_account = Some(account_id);
    let _ = state.view();
    // Account popover with a very long name/email still renders inside the clamped overlay.
    if let Some(account) = state.snapshot.accounts.first_mut() {
        account.display_name =
            String::from("A very long personal account display name that must wrap or clip");
    }
    state.mailbox.floating_menu = Some(crate::app::mailbox_list::FloatingMenu::AccountPopover {
        highlighted: 0,
    });
    state.surface = ActiveSurface::MailboxList;
    let _ = state.view();
    state.mailbox.floating_menu = None;

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tab_cycles_forward_and_shift_tab_reverses_on_every_surface() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-tab-cycle", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    let surfaces = [
        {
            state.surface = ActiveSurface::SignIn;
            state.sign_in = SignInForm::new();
            state.sign_in.servers_expanded = true;
            ActiveSurface::SignIn
        },
        {
            state.surface = ActiveSurface::MailboxList;
            state.mailbox.page_loaded = true;
            state.mailbox.page = ThreadListPage {
                total_count: 1,
                unread_count: 1,
                offset: 0,
                rows: vec![sample_row(&account_id)],
            };
            ActiveSurface::MailboxList
        },
        {
            state.surface = ActiveSurface::MessageView;
            state.message_view.account_id = Some(account_id.clone());
            state.message_view.detail = Some(sample_detail(&account_id));
            ActiveSurface::MessageView
        },
        {
            state.surface = ActiveSurface::Preferences;
            state.expanded_identities.insert(account_id.clone());
            state.selected_folders_account = Some(account_id.clone());
            ActiveSurface::Preferences
        },
    ];

    for surface in surfaces {
        state.surface = surface;
        state.restored_focus = None;
        let stops = state.surface_focus_stops();
        assert!(!stops.is_empty(), "{surface:?} must expose focus stops");
        let expected: Vec<_> = stops.iter().map(|stop| stop.target.clone()).collect();
        let first = expected[0].clone();
        let last = expected[expected.len() - 1].clone();

        // Every press advances exactly one stop in visual order.
        state.surface_focus = Some(first.clone());
        let mut visited = vec![first.clone()];
        for _ in 1..expected.len() {
            let _ = state.handle_surface_focus_move(1);
            visited.push(state.surface_focus.clone().expect("focused stop"));
        }
        assert_eq!(
            visited, expected,
            "{surface:?} Tab must visit every stop in order"
        );

        // One further press wraps forward; Shift+Tab from the first wraps backward.
        let _ = state.handle_surface_focus_move(1);
        assert_eq!(
            state.surface_focus,
            Some(first),
            "{surface:?} Tab must wrap to the first stop"
        );

        let _ = state.handle_surface_focus_move(-1);
        assert_eq!(
            state.surface_focus,
            Some(last),
            "{surface:?} Shift+Tab must wrap to the last stop"
        );
    }

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn enter_activation_matches_click_and_disabled_stops_are_skipped() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-activate", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::Preferences;
    state.surface_focus = Some(SurfaceFocus::Preferences(PreferencesFocus::AddAccount));
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(state.surface, ActiveSurface::SignIn);

    // A disabled Connect stop is skipped; all Sign In stops disappear while connecting.
    state.sign_in.connecting = true;
    assert!(state.surface_focus_stops().is_empty());
    state.sign_in.connecting = false;

    // Preset activation changes the provider exactly like the preset button does.
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::new();
    state.surface_focus = Some(SurfaceFocus::SignIn(SignInFocus::Preset(
        ProviderKind::Custom,
    )));
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(state.sign_in.provider, ProviderKind::Custom);

    // Sync stop is hidden while the active scope is syncing.
    state.surface = ActiveSurface::MailboxList;
    state.surface_focus = None;
    assert!(
        state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::Sync))
    );
    state.sync_statuses.insert(
        account_id_clone(&state),
        mail_core::domain::SyncStatus {
            account_id: account_id_clone(&state),
            connectivity: mail_core::domain::SyncConnectivity::Syncing,
            pending_ops_count: 0,
            initial_sync_completed: true,
            missing_credentials: false,
        },
    );
    assert!(
        !state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::Sync))
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

fn account_id_clone(state: &AppState) -> mail_core::domain::AccountId {
    state
        .snapshot
        .accounts
        .first()
        .expect("account")
        .account_id
        .clone()
}

#[test]
fn mouse_press_clears_the_keyboard_stop() {
    let event = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    assert!(matches!(
        crate::app::focus::map_surface_key_event(
            event,
            event::Status::Captured,
            window::Id::unique()
        ),
        Some(Message::SurfaceClearFocus)
    ));
}

#[test]
fn captured_escape_still_maps_to_surface_escape() {
    for status in [event::Status::Ignored, event::Status::Captured] {
        assert!(
            matches!(
                crate::app::focus::map_surface_key_event(
                    key_event(Key::Named(Named::Escape), false),
                    status,
                    window::Id::unique()
                ),
                Some(Message::SurfaceEscape)
            ),
            "Escape must reach the search-clearing layer even when a text input captured it"
        );
    }
}

#[test]
fn focused_helper_styles_keep_the_primary_ring() {
    let ring = focus_ring_style(true);
    assert_eq!(ring.border.color, tokens::PRIMARY);
    assert_eq!(ring.border.width, tokens::FOCUS_RING_WIDTH);
    assert_eq!(focus_ring_style(false).border.color, iced::Color::TRANSPARENT);

    let icon = icon_button_style(false, true, button::Status::Active);
    assert_eq!(icon.border.color, tokens::PRIMARY);
    assert_eq!(icon.border.width, tokens::FOCUS_RING_WIDTH);

    let preset = preset_button_style(false, true, button::Status::Active);
    assert_eq!(preset.border.color, tokens::PRIMARY);
    assert_eq!(preset.border.width, tokens::FOCUS_RING_WIDTH);

    let chip = filter_chip_style(false, true, button::Status::Active);
    assert_eq!(chip.border.color, tokens::PRIMARY);
    assert_eq!(chip.border.width, tokens::FOCUS_RING_WIDTH);

    // The active chip's own border is transparent, so focus is the only ring it can show.
    let active_chip = filter_chip_style(true, true, button::Status::Active);
    assert_eq!(active_chip.border.color, tokens::PRIMARY);
    assert_eq!(active_chip.border.width, tokens::FOCUS_RING_WIDTH);

    let unfocused = icon_button_style(false, false, button::Status::Active);
    assert_eq!(unfocused.border.width, 0.0);
}

#[test]
fn escape_clears_search_before_restored_focus() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-esc-search", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.search_query = String::from("invoice");
    state.restored_focus = Some(crate::app::modal::FocusTarget::FolderTrigger);
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Folder));

    let task = state.update(Message::SurfaceEscape);
    assert!(
        state.mailbox.search_query.is_empty(),
        "first Esc must clear the active search, not only restored focus"
    );
    drop(task);

    // Menu layering: Esc closes the menu without touching the search.
    state.mailbox.search_query = String::from("invoice");
    state.mailbox.floating_menu =
        Some(crate::app::mailbox_list::FloatingMenu::FolderDropdown { highlighted: 0 });
    let _ = state.update(Message::SurfaceEscape);
    assert!(state.mailbox.floating_menu.is_none());
    assert_eq!(state.mailbox.search_query, "invoice");

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ime_events_and_text_stops_never_activate() {
    let ime_events = [
        Event::InputMethod(iced_runtime::core::input_method::Event::Preedit(
            String::from("に"),
            None,
        )),
        Event::InputMethod(iced_runtime::core::input_method::Event::Commit(
            String::from("日本"),
        )),
    ];
    for event in ime_events.clone() {
        let win = window::Id::unique();
        // Every custom key map ignores composition events: no submit, no focus move.
        for mapped in [
            crate::app::focus::map_surface_key_event(event.clone(), event::Status::Ignored, win),
            crate::app::mailbox_list::map_mailbox_row_key_event(
                event.clone(),
                event::Status::Ignored,
                win,
            ),
            crate::app::composer::map_composer_key_event(
                event.clone(),
                event::Status::Ignored,
                win,
            ),
            crate::app::message_view::map_quick_reply_key_event(
                event.clone(),
                event::Status::Ignored,
                win,
            ),
            crate::app::modal::map_modal_event(event.clone(), event::Status::Ignored, win),
            crate::app::mailbox_list::map_floating_menu_event(
                event.clone(),
                event::Status::Ignored,
                win,
            ),
        ] {
            assert!(
                mapped.is_none(),
                "IME composition must never map to an action"
            );
        }
    }
    // A captured Enter (text editor) is ignored by the surface mapper.
    assert!(
        crate::app::focus::map_surface_key_event(
            key_event(Key::Named(Named::Enter), false),
            event::Status::Captured,
            window::Id::unique()
        )
        .is_none()
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-ime", Ok(()), Ok(())));
    let snap = rt.block_on(core.snapshot()).expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::SignIn;
    state.surface_focus = Some(SurfaceFocus::SignIn(SignInFocus::Email));
    let task = state.update(Message::SurfaceActivateFocus);
    assert_eq!(task.units(), 0, "text stop activation is a no-op");
    assert!(!state.sign_in.connecting, "no submit fired during composition");

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn drafts_skip_reset_and_all_clear_uses_distinct_sync_stops() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-empty-stops", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    snap.accounts = vec![dummy_account()];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MailboxList;

    // Drafts render no Reset control, so no Reset stop may exist even with stale filters.
    state.mailbox.folder = StandardFolder::Drafts;
    state.mailbox.page_loaded = true;
    state.mailbox.unread_only = true;
    let stops = state.surface_focus_stops();
    assert!(
        !stops
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::Reset)),
        "Drafts empty state has no Reset control"
    );

    // All Clear renders header Sync and the quiet empty-state Sync; they must be distinct stops.
    state.mailbox.folder = StandardFolder::Inbox;
    state.mailbox.unread_only = false;
    state.mailbox.page = ThreadListPage::default();
    let stops = state.surface_focus_stops();
    let sync_count = stops
        .iter()
        .filter(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::Sync))
        .count();
    let empty_sync_count = stops
        .iter()
        .filter(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::EmptySync))
        .count();
    assert_eq!(sync_count, 1);
    assert_eq!(empty_sync_count, 1);

    // The Folders account selector becomes an inert stop only with 2+ accounts.
    state.surface = ActiveSurface::Preferences;
    assert!(
        !state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Preferences(PreferencesFocus::FoldersAccount))
    );
    state.snapshot.accounts.push(dummy_account());
    assert!(
        state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Preferences(PreferencesFocus::FoldersAccount))
    );
    state.surface_focus = Some(SurfaceFocus::Preferences(PreferencesFocus::FoldersAccount));
    let _ = state.view();

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tab_onto_row_triage_mirrors_fields_and_activates_triage() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-row-triage", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let mut row = sample_row(&account_id);
    row.is_unread = true;
    let thread_id = row.thread_id.clone();
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![row],
    };

    // Start on the row stop and Tab forward into its first triage control.
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Row(thread_id.clone())));
    let _ = state.handle_surface_focus_move(1);
    assert_eq!(state.surface_focus, Some(SurfaceFocus::Mailbox(
        MailboxFocus::RowTriage(thread_id.clone(), crate::app::mailbox_list::RowTriageControl::ToggleRead)
    )));
    assert_eq!(state.mailbox.focused_thread_row, Some(thread_id.clone()));
    assert_eq!(
        state.mailbox.focused_triage_control,
        Some(crate::app::mailbox_list::RowTriageControl::ToggleRead)
    );

    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(state.surface, ActiveSurface::MailboxList, "triage must not open the thread");
    assert!(
        !state.mailbox.page.rows[0].is_unread,
        "Enter marks the focused row read"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn focused_stops_render_and_loading_has_no_tick_subscription() {
    use iced_runtime::futures::subscription;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-ring", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));
    assert_eq!(
        state.mailbox.viewport_height, 436.0,
        "the 44px compact title bar must be subtracted from the viewport"
    );

    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    for stop in state.surface_focus_stops() {
        state.surface_focus = Some(stop.target.clone());
        let _ = state.view();
    }

    // Preferences always renders a loading-free surface: base 4 + surface listener only.
    state.surface = ActiveSurface::Preferences;
    state.surface_focus = None;
    let recipes = subscription::into_recipes(state.subscription()).len();
    assert_eq!(recipes, 5, "no 80ms loading tick subscription may exist");

    // Message View loading state still renders a static bar with the same subscription count.
    state.surface = ActiveSurface::MessageView;
    state.message_view.loading = true;
    let _ = state.view();
    let recipes = subscription::into_recipes(state.subscription()).len();
    assert_eq!(recipes, 5, "loading state must not add an animation subscription");

    let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 720.0)));
    assert_eq!(
        state.mailbox.viewport_height, 686.0,
        "the 34px desktop title bar must be subtracted from the viewport"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn focus_activation_is_driven_through_the_surface_message() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-message-view", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::Back));
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    // Mouse clear also clears a stale restored ring via the ClearRestoredFocus task.
    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::Back));
    state.restored_focus = Some(crate::app::modal::FocusTarget::FolderTrigger);
    let task = state.update(Message::SurfaceClearFocus);
    for message in rt.block_on(drive_all_tasks(task)) {
        let _ = state.update(message);
    }
    assert!(state.surface_focus.is_none());
    assert!(state.restored_focus.is_none());

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn mailbox_with_rows_keeps_the_surface_and_row_listeners() {
    use iced::futures::{StreamExt, stream};
    use iced_runtime::futures::subscription;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-subscription", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![sample_row(&account_id)],
    };

    let mut recipes = subscription::into_recipes(state.subscription());
    assert_eq!(
        recipes.len(),
        6,
        "a populated mailbox keeps the surface listener and adds the row listener"
    );
    let row_listener = recipes.pop().expect("row listener");
    let surface_listener = recipes.pop().expect("surface listener");

    let win_id = window::Id::unique();
    let tab = key_event(Key::Named(Named::Tab), false);
    let input = stream::iter([subscription::Event::Interaction {
        window: win_id,
        event: tab,
        status: event::Status::Ignored,
    }])
    .boxed();
    let msgs = rt.block_on(surface_listener.stream(input).collect::<Vec<_>>());
    assert!(
        matches!(msgs.as_slice(), [Message::SurfaceFocusMove(1)]),
        "Tab must still reach the surface focus model with rows present: {msgs:?}"
    );

    let down = key_event(Key::Named(Named::ArrowDown), false);
    let input = stream::iter([subscription::Event::Interaction {
        window: win_id,
        event: down,
        status: event::Status::Ignored,
    }])
    .boxed();
    let msgs = rt.block_on(row_listener.stream(input).collect::<Vec<_>>());
    assert!(
        matches!(msgs.as_slice(), [Message::MailboxFocusRowMove(1)]),
        "ArrowDown must still reach the row listener with rows present: {msgs:?}"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn message_view_triage_stops_activate_the_same_actions_as_clicks() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("reading-view-triage-focus", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    let mut detail = sample_detail(&account_id);
    detail.is_unread = true;
    detail.messages[0].is_unread = true;
    let thread_id = detail.thread_id.clone();

    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id);
    state.message_view.folder = StandardFolder::Inbox;
    state.message_view.detail = Some(detail);

    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::Triage(
        RowTriageControl::ToggleRead,
    )));
    let _ = state.activate_surface_stop();
    let detail = state.message_view.detail.as_ref().expect("detail");
    assert!(
        !detail.is_unread,
        "Enter on the focused Mark read stop must mark the thread read"
    );
    assert!(detail.messages.iter().all(|message| !message.is_unread));

    state.message_view.folder = StandardFolder::Trash;
    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::Triage(
        RowTriageControl::Delete,
    )));
    let _ = state.activate_surface_stop();
    assert!(
        state.modal.is_some(),
        "Enter on Delete in Trash must open the same confirmation the click path opens"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn mailbox_skeleton_hides_reset_and_pagination_stops() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mailbox-skeleton-stops", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MailboxList;

    // Initial sync skeleton: no Reset control is rendered, so it must not be a focus stop.
    state.mailbox.unread_only = true;
    state.mailbox.page_loaded = false;
    assert!(state.mailbox_stream_skeleton_active());
    let stops = state.surface_focus_stops();
    assert!(
        !stops
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::Reset)),
        "Reset must not be reachable while the stream renders skeletons"
    );

    // A page in flight with no rows yet: pagination is not rendered either.
    state.mailbox.page_loaded = true;
    state.mailbox.current_page = 1;
    state.mailbox.page = ThreadListPage {
        total_count: 26,
        unread_count: 26,
        offset: 25,
        rows: Vec::new(),
    };
    assert!(state.mailbox_stream_skeleton_active());
    let stops = state.surface_focus_stops();
    assert!(
        !stops.iter().any(|stop| matches!(
            stop.target,
            SurfaceFocus::Mailbox(
                MailboxFocus::PrevPage | MailboxFocus::NextPage | MailboxFocus::Page(_)
            )
        )),
        "pagination stops must not exist while the stream renders skeletons"
    );

    // Landing the rows restores both the rows and the pagination stop.
    state.mailbox.page.rows = vec![sample_row(&account_id)];
    assert!(!state.mailbox_stream_skeleton_active());
    let stops = state.surface_focus_stops();
    assert!(
        stops
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Mailbox(MailboxFocus::PrevPage)),
        "PrevPage must return once rows render"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}
