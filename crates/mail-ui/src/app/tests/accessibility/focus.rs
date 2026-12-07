//! Surface focus traversal, activation, mouse clear, and Quick Reply hand-off.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{Key, key::Named};
use iced::mouse;
use iced::widget::button;
use iced::window;
use mail_core::domain::{
    DraftId, DraftKind, LocalDraft, ProviderKind, StandardFolder, SyncConnectivity, SyncStatus,
    ThreadId, ThreadListPage,
};

use super::{key_event, sample_detail, sample_row};
use crate::app::focus::{
    FocusScroll, MailboxFocus, MessageViewFocus, ONBOARDING_SCROLL_ID, OnboardingFocus,
    PREFERENCES_SCROLL_ID, PreferencesFocus, SIGN_IN_SCROLL_ID, SignInFocus, SurfaceFocus,
    SurfaceListenerMode,
};
use crate::app::mailbox_list::{RowTriageControl, filter_chip_style};
use crate::app::message_view::QuickReplyFocus;
use crate::app::sign_in::SignInForm;
use crate::app::tests::{boot_test_core, drive_all_tasks, drive_output, dummy_account};
use crate::app::widgets::{
    focus_ring_pill_style, focus_ring_style, icon_button_style, preset_button_style,
};
use crate::app::{ActiveSurface, AppState, Message};
use crate::theme::tokens;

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
            state.sign_in = SignInForm::for_edit(&state.snapshot.accounts[0]);
            state.sign_in.servers_expanded = true;
            ActiveSurface::SignIn
        },
        {
            state.surface = ActiveSurface::Onboarding;
            state.onboarding = Some(crate::app::onboarding::OnboardingSession::new(
                crate::app::onboarding::SessionMode::FirstRun,
                crate::app::onboarding::EntrySurface::ColdLaunch,
            ));
            ActiveSurface::Onboarding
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
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(
        state.onboarding.as_ref().map(|session| session.mode),
        Some(crate::app::onboarding::SessionMode::AddAccount)
    );

    // Leave Onboarding so the Edit Account stop checks below run on their own surface.
    state.onboarding = None;
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::for_edit(&state.snapshot.accounts[0]);

    // A disabled Save stop is skipped; all Edit Account stops disappear while saving.
    state.sign_in.connecting = true;
    assert!(state.surface_focus_stops().is_empty());
    state.sign_in.connecting = false;

    // Preset activation changes the provider exactly like the preset button does.
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::for_edit(&state.snapshot.accounts[0]);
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
        SyncStatus {
            account_id: account_id_clone(&state),
            connectivity: SyncConnectivity::Syncing,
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
fn focused_helper_styles_keep_the_primary_ring() {
    assert_eq!(tokens::FOCUS_RING_OFFSET, 2.0);

    let ring = focus_ring_style(true);
    assert_eq!(ring.border.color, tokens::PRIMARY);
    assert_eq!(ring.border.width, tokens::FOCUS_RING_WIDTH);
    assert_eq!(ring.border.radius, tokens::RADIUS_SM.into());
    assert_eq!(
        focus_ring_style(false).border.color,
        iced::Color::TRANSPARENT
    );

    let pill_ring = focus_ring_pill_style(true);
    assert_eq!(pill_ring.border.color, tokens::PRIMARY);
    assert_eq!(pill_ring.border.width, tokens::FOCUS_RING_WIDTH);
    assert_eq!(pill_ring.border.radius, tokens::RADIUS_FULL.into());
    assert_eq!(
        focus_ring_pill_style(false).border.color,
        iced::Color::TRANSPARENT
    );

    // Icon buttons and filter chips delegate focus to the outer 2px-offset focus_ring wrapper.
    let icon = icon_button_style(false, button::Status::Active);
    assert_eq!(icon.border.width, 0.0);

    let chip = filter_chip_style(false, button::Status::Active);
    assert_eq!(chip.border.width, tokens::HAIRLINE_WIDTH);
    assert_eq!(chip.border.radius, tokens::RADIUS_FULL.into());

    let active_chip = filter_chip_style(true, button::Status::Active);
    assert_eq!(active_chip.border.width, 0.0);
    assert_eq!(active_chip.border.radius, tokens::RADIUS_FULL.into());

    // Preset button style keeps its legacy focused fallback for Onboarding's Custom TLS buttons.
    let preset = preset_button_style(false, true, button::Status::Active);
    assert_eq!(preset.border.color, tokens::PRIMARY);
    assert_eq!(preset.border.width, tokens::FOCUS_RING_WIDTH);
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

    // The Folders account selector becomes an active focus stop only with 2+ accounts.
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
    assert_eq!(
        state.surface_focus,
        Some(SurfaceFocus::Mailbox(MailboxFocus::RowTriage(
            thread_id.clone(),
            RowTriageControl::ToggleRead
        )))
    );
    assert_eq!(state.mailbox.focused_thread_row, Some(thread_id.clone()));
    assert_eq!(
        state.mailbox.focused_triage_control,
        Some(RowTriageControl::ToggleRead)
    );

    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(
        state.surface,
        ActiveSurface::MailboxList,
        "triage must not open the thread"
    );
    assert!(
        !state.mailbox.page.rows[0].is_unread,
        "Enter marks the focused row read"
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

fn quick_reply_draft(account_id: &mail_core::domain::AccountId) -> LocalDraft {
    LocalDraft {
        draft_id: DraftId::new_v7(),
        account_id: account_id.clone(),
        thread_id: Some(ThreadId::new_v7()),
        draft_kind: DraftKind::QuickReply,
        sender_identity_id: None,
        to_addrs: vec![String::from("alice@example.test")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: String::from("Re: Hello"),
        body_text: String::from("Reply body"),
        in_reply_to: None,
        references_header: None,
        attachments: Vec::new(),
        updated_at: String::new(),
        updated_at_ms: 0,
    }
}

#[test]
fn quick_reply_listener_mode_tracks_dock_focus_not_the_open_draft() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("quick-reply-listener", Ok(()), Ok(())));
    let snap = rt.block_on(core.snapshot()).expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MessageView;
    state.message_view.quick_reply.draft =
        Some(quick_reply_draft(&mail_core::domain::AccountId::new_v7()));

    assert_eq!(
        state.surface_listener_mode(),
        SurfaceListenerMode::Surface,
        "an open Quick Reply draft must not steal Tab from the header stops"
    );
    state.message_view.quick_reply.focus = Some(QuickReplyFocus::Body);
    assert_eq!(
        state.surface_listener_mode(),
        SurfaceListenerMode::QuickReply,
        "the dock only owns keys while its own focus is set"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn message_view_stops_reach_header_before_the_quick_reply_stop() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("quick-reply-stops", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    state.message_view.quick_reply.draft = Some(quick_reply_draft(&account_id));

    let targets: Vec<_> = state
        .surface_focus_stops()
        .into_iter()
        .map(|stop| stop.target)
        .collect();
    let back = targets
        .iter()
        .position(|target| *target == SurfaceFocus::MessageView(MessageViewFocus::Back))
        .expect("Back stop");
    let reply = targets
        .iter()
        .position(|target| *target == SurfaceFocus::MessageView(MessageViewFocus::Reply))
        .expect("Reply stop");
    let quick_reply = targets
        .iter()
        .position(|target| *target == SurfaceFocus::MessageView(MessageViewFocus::QuickReply))
        .expect("QuickReply stop");
    assert!(back < reply);
    assert!(reply < quick_reply);
    assert_eq!(
        targets.last(),
        Some(&SurfaceFocus::MessageView(MessageViewFocus::QuickReply)),
        "the dock is the final Message View stop"
    );

    // Preparing or sending hides the dock stop.
    state.message_view.quick_reply.preparing = true;
    assert!(
        !state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::MessageView(MessageViewFocus::QuickReply))
    );
    state.message_view.quick_reply.preparing = false;
    state.message_view.quick_reply.sending = true;
    assert!(
        !state
            .surface_focus_stops()
            .iter()
            .any(|stop| stop.target == SurfaceFocus::MessageView(MessageViewFocus::QuickReply))
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn activating_quick_reply_stop_focuses_the_dock_body() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("quick-reply-activate", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    state.message_view.quick_reply.draft = Some(quick_reply_draft(&account_id));

    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::QuickReply));
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Body),
        "activating the stop must hand focus to the dock body"
    );
    assert_eq!(
        state.surface_listener_mode(),
        SurfaceListenerMode::QuickReply
    );

    // Tab now runs through the Quick Reply mapper instead of the surface mapper.
    let _ = state.update(Message::QuickReplyFocusMove(1));
    assert_eq!(
        state.message_view.quick_reply.focus,
        Some(QuickReplyFocus::Expand)
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tab_scrolls_scrollable_surfaces_and_leaves_fixed_chrome_alone() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("surface-tab-scroll", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let account = dummy_account();
    let account_id = account.account_id.clone();
    snap.accounts = vec![account.clone()];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    // 1) MailboxList: header/pagination stay put; rows and row-triage scroll by THREAD_ROW_STRIDE.
    let rows: Vec<_> = (0..5).map(|_| sample_row(&account_id)).collect();
    let row0_id = rows[0].thread_id.clone();
    let row3_id = rows[3].thread_id.clone();
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 30,
        unread_count: 5,
        offset: 0,
        rows,
    };
    let mailbox_stops = state.surface_focus_stops();
    assert_eq!(
        state.scroll_for_focus_stop(&mailbox_stops, &SurfaceFocus::Mailbox(MailboxFocus::Logo)),
        None
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &mailbox_stops,
            &SurfaceFocus::Mailbox(MailboxFocus::NextPage)
        ),
        None
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &mailbox_stops,
            &SurfaceFocus::Mailbox(MailboxFocus::Row(row0_id.clone()))
        ),
        Some(FocusScroll::Absolute {
            id: state.mailbox.scrollable_id.clone(),
            y: 0.0,
        })
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &mailbox_stops,
            &SurfaceFocus::Mailbox(MailboxFocus::RowTriage(
                row3_id.clone(),
                RowTriageControl::ToggleRead
            ))
        ),
        Some(FocusScroll::Absolute {
            id: state.mailbox.scrollable_id.clone(),
            y: 3.0 * tokens::THREAD_ROW_STRIDE,
        })
    );
    // Moving onto a header stop returns 1 focus operation; moving onto a row batches focus + scroll.
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Logo));
    assert_eq!(state.handle_surface_focus_move(1).units(), 1);
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::StarredFilter));
    assert_eq!(state.handle_surface_focus_move(1).units(), 2);
    assert_eq!(
        state.surface_focus,
        Some(SurfaceFocus::Mailbox(MailboxFocus::Row(row0_id)))
    );

    // 2) Preferences: proportional relative offsets 0.0..=1.0 on PREFERENCES_SCROLL_ID.
    state.surface = ActiveSurface::Preferences;
    let pref_stops = state.surface_focus_stops();
    let pref_first = pref_stops.first().expect("first pref stop").target.clone();
    let pref_last = pref_stops.last().expect("last pref stop").target.clone();
    assert_eq!(
        state.scroll_for_focus_stop(&pref_stops, &pref_first),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(PREFERENCES_SCROLL_ID),
            y: 0.0,
        })
    );
    assert_eq!(
        state.scroll_for_focus_stop(&pref_stops, &pref_last),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(PREFERENCES_SCROLL_ID),
            y: 1.0,
        })
    );
    state.surface_focus = Some(pref_first);
    assert_eq!(state.handle_surface_focus_move(1).units(), 2);

    // 3) Edit Account (SignIn): proportional relative offsets 0.0..=1.0 on SIGN_IN_SCROLL_ID.
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::for_edit(&account);
    let sign_in_stops = state.surface_focus_stops();
    let edit_first = sign_in_stops.first().expect("first edit").target.clone();
    let edit_last = sign_in_stops.last().expect("last edit").target.clone();
    assert_eq!(
        state.scroll_for_focus_stop(&sign_in_stops, &edit_first),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(SIGN_IN_SCROLL_ID),
            y: 0.0,
        })
    );
    assert_eq!(
        state.scroll_for_focus_stop(&sign_in_stops, &edit_last),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(SIGN_IN_SCROLL_ID),
            y: 1.0,
        })
    );

    // 4) Onboarding: fixed header/footer stops return None; scrollable body stops snap proportionally.
    let mut session = crate::app::onboarding::OnboardingSession::new(
        crate::app::onboarding::SessionMode::FirstRun,
        crate::app::onboarding::EntrySurface::ColdLaunch,
    );
    session.step = crate::app::onboarding::Step::Provider;
    state.onboarding = Some(session);
    state.surface = ActiveSurface::Onboarding;
    let onb_stops = state.surface_focus_stops();
    assert_eq!(
        state.scroll_for_focus_stop(&onb_stops, &SurfaceFocus::Onboarding(OnboardingFocus::Back)),
        None
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &onb_stops,
            &SurfaceFocus::Onboarding(OnboardingFocus::Primary)
        ),
        None
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &onb_stops,
            &SurfaceFocus::Onboarding(OnboardingFocus::ProviderHelp)
        ),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(ONBOARDING_SCROLL_ID),
            y: 0.0,
        })
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &onb_stops,
            &SurfaceFocus::Onboarding(OnboardingFocus::ProviderTile(ProviderKind::Custom))
        ),
        Some(FocusScroll::Relative {
            id: iced::widget::Id::new(ONBOARDING_SCROLL_ID),
            y: 1.0,
        })
    );
    state.onboarding = None;

    // 5) MessageView: fixed header stops return None; QuickReply snaps to the bottom (1.0).
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.detail = Some(sample_detail(&account_id));
    state.message_view.quick_reply.draft = Some(quick_reply_draft(&account_id));
    let mv_stops = state.surface_focus_stops();
    assert_eq!(
        state.scroll_for_focus_stop(
            &mv_stops,
            &SurfaceFocus::MessageView(MessageViewFocus::Back)
        ),
        None
    );
    assert_eq!(
        state.scroll_for_focus_stop(
            &mv_stops,
            &SurfaceFocus::MessageView(MessageViewFocus::QuickReply)
        ),
        Some(FocusScroll::Relative {
            id: state.message_view.scrollable_id.clone(),
            y: 1.0,
        })
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn preferences_pick_lists_cycle_via_keyboard_enter_and_space() {
    use mail_core::credentials::SecretString;
    use mail_core::domain::{AddAccountRequest, TlsMode};

    let make_req = |name: &str, email: &str| AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from(name),
        from_email: String::from(email),
        imap_host: String::from("imap.example.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from(email),
        imap_password: SecretString::new("secret-imap"),
        smtp_host: String::from("smtp.example.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from(email),
        smtp_password: SecretString::new("secret-smtp"),
    };

    let (root, _paths, _creds, core) = boot_test_core("prefs-picklist-kbd", Ok(()), Ok(())).await;
    let acct1 = core
        .add_account(make_req("Alpha", "alpha@m41domain.example"))
        .await
        .expect("add acct1");
    let acct2 = core
        .add_account(make_req("Beta", "beta@m41domain.example"))
        .await
        .expect("add acct2");
    let snap = core.snapshot().await.expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.snapshot.accounts[0].remote_folders = vec![
        String::from("Archive"),
        String::from("CustomArchive"),
        String::from("Junk"),
        String::from("Sent"),
        String::from("Trash"),
    ];
    let _ = state.update(Message::OpenPreferences);

    // Verify Enter and Space both map to SurfaceActivateFocus.
    for key in [Key::Named(Named::Enter), Key::Named(Named::Space)] {
        assert!(matches!(
            crate::app::focus::map_surface_key_event(
                key_event(key, false),
                event::Status::Ignored,
                window::Id::unique(),
            ),
            Some(Message::SurfaceActivateFocus)
        ));
    }

    // 1) Activating FoldersAccount cycles Alpha -> Beta -> Alpha (wrapping around).
    assert_eq!(
        state
            .selected_folders_account_summary()
            .map(|a| a.account_id.clone()),
        Some(acct1.account_id.clone())
    );
    state.surface_focus = Some(SurfaceFocus::Preferences(PreferencesFocus::FoldersAccount));
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(
        state.selected_folders_account,
        Some(acct2.account_id.clone())
    );
    let _ = state.update(Message::SurfaceActivateFocus);
    assert_eq!(
        state.selected_folders_account,
        Some(acct1.account_id.clone())
    );

    // 2) Activating FolderPicker(Archive) cycles to the next remote folder option and persists it.
    state.surface_focus = Some(SurfaceFocus::Preferences(PreferencesFocus::FolderPicker(
        StandardFolder::Archive,
    )));
    let cycle_task = state.update(Message::SurfaceActivateFocus);
    assert_eq!(cycle_task.units(), 1);
    let cycle_msg = drive_output(cycle_task).await;
    let reload_task = state.update(cycle_msg);
    let snap_msg = drive_output(reload_task).await;
    let _ = state.update(snap_msg);
    assert!(state.folder_mapping_error.is_none());
    assert!(
        state.snapshot.accounts[0]
            .folder_mappings
            .iter()
            .any(|m| m.standard_folder == StandardFolder::Archive
                && m.remote_folder_name == "CustomArchive")
    );

    // 3) Cycling past the last sorted option wraps around to the first option ("Archive").
    let last_task = state.update(Message::SetFolderMapping(
        acct1.account_id.clone(),
        StandardFolder::Archive,
        String::from("ZArchive"),
    ));
    let last_msg = drive_output(last_task).await;
    let reload_last = state.update(last_msg);
    let snap_last = drive_output(reload_last).await;
    let _ = state.update(snap_last);
    let wrap_task = state.update(Message::SurfaceActivateFocus);
    assert_eq!(wrap_task.units(), 1);
    let wrap_msg = drive_output(wrap_task).await;
    let reload_wrap = state.update(wrap_msg);
    let snap_wrap = drive_output(reload_wrap).await;
    let _ = state.update(snap_wrap);
    assert!(
        state.snapshot.accounts[0]
            .folder_mappings
            .iter()
            .any(|m| m.standard_folder == StandardFolder::Archive
                && m.remote_folder_name == "Archive")
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}
