//! Full-surface rendering and static focus-ring/subscription checks.

use std::sync::Arc;

use mail_core::domain::ThreadListPage;

use super::{sample_detail, sample_row};
use crate::app::focus::{MailboxFocus, SurfaceFocus};
use crate::app::sign_in::SignInForm;
use crate::app::tests::{boot_test_core, dummy_account};
use crate::app::{ActiveSurface, AppState, Message};

#[test]
fn all_surfaces_render_at_640_without_panicking() {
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

    // Onboarding first run.
    state.onboarding = Some(crate::app::onboarding::OnboardingSession::new(
        crate::app::onboarding::SessionMode::FirstRun,
        crate::app::onboarding::EntrySurface::ColdLaunch,
    ));
    state.surface = ActiveSurface::Onboarding;
    let _ = state.view();

    // Edit Account (collapsed and expanded servers).
    state.onboarding = None;
    state.surface = ActiveSurface::SignIn;
    state.sign_in = SignInForm::for_edit(&state.snapshot.accounts[0]);
    state.sign_in.servers_expanded = false;
    let _ = state.view();
    state.sign_in.servers_expanded = true;
    let _ = state.view();

    // Mailbox list with a focused triage row, then the All Clear empty state.
    let row = sample_row(&account_id);
    let row_id = row.thread_id.clone();
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.page_loaded = true;
    state.mailbox.page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![row],
    };
    state.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::RowTriage(
        row_id,
        crate::app::mailbox_list::RowTriageControl::Delete,
    )));
    let _ = state.view();
    state.surface_focus = None;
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
    let _ = state.open_composer(
        Some(account_id.clone()),
        mail_core::domain::DraftPrefill::Compose,
    );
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
    state.mailbox.floating_menu =
        Some(crate::app::mailbox_list::FloatingMenu::AccountPopover { highlighted: 0 });
    state.surface = ActiveSurface::MailboxList;
    let _ = state.view();
    state.mailbox.floating_menu = None;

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
    let (root, _paths, _creds, core) = rt.block_on(boot_test_core("surface-ring", Ok(()), Ok(())));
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
    assert_eq!(
        recipes, 5,
        "loading state must not add an animation subscription"
    );

    let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 720.0)));
    assert_eq!(
        state.mailbox.viewport_height, 686.0,
        "the 34px desktop title bar must be subtracted from the viewport"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}
