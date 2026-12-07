//! Layered Esc and IME composition guards.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{Key, key::Named};
use iced::window;

use super::key_event;
use crate::app::focus::{MailboxFocus, SignInFocus, SurfaceFocus};
use crate::app::tests::{boot_test_core, dummy_account};
use crate::app::{ActiveSurface, AppState, Message};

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
    let (root, _paths, _creds, core) = rt.block_on(boot_test_core("surface-ime", Ok(()), Ok(())));
    let snap = rt.block_on(core.snapshot()).expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    state.surface = ActiveSurface::SignIn;
    state.surface_focus = Some(SurfaceFocus::SignIn(SignInFocus::Email));
    let task = state.update(Message::SurfaceActivateFocus);
    assert_eq!(task.units(), 0, "text stop activation is a no-op");
    assert!(
        !state.sign_in.connecting,
        "no submit fired during composition"
    );

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(root);
}
