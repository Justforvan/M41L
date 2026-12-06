use std::time::Duration;

use iced::widget::text_editor;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountRemovalInspection, AddAccountRequest, MessageId, ProviderKind, StandardFolder,
    ThreadId, TlsMode,
};
use mail_core::service::CoreEvent;

use super::composer::state_with_account;
use super::message_view::open_thread_with_quick_reply;
use super::{boot_test_core, drive_all_tasks, drive_output, drive_task_actions};
use crate::app::composer::ComposerField;
use crate::app::focus::{MessageViewFocus, SurfaceFocus};
use crate::app::modal::ConfirmationModal;
use crate::app::{ActiveSurface, AppState, Message};
use crate::platform::ipc::{LaunchIntent, dispatch_frame, encode_frame};

async fn drive_until_settled(state: &mut AppState, mut task: iced::Task<Message>) {
    for _ in 0..8 {
        if task.units() == 0 {
            return;
        }
        let messages = drive_all_tasks(task).await;
        let mut next_tasks = Vec::new();
        for msg in messages {
            let next = state.update(msg);
            if next.units() > 0 {
                next_tasks.push(next);
            }
        }
        task = iced::Task::batch(next_tasks);
    }
}

fn seed_thread_message(
    paths: &mail_core::storage_paths::AppPaths,
    account_id: &AccountId,
    thread_id: &ThreadId,
    message_id: &MessageId,
    folder: &str,
    subject: &str,
) {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.execute(
        "INSERT INTO threads (
            thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, ?3, '', '2026-12-01T00:00:00Z', 1000, 1, 0, 1, 1000, 1000)",
        rusqlite::params![thread_id.as_str(), account_id.as_str(), subject],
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
            'INBOX', 1, ?5,
            ?6, NULL, '[]',
            'Alice', 'alice@example.com', '[\"me@example.com\"]', '[]',
            'me@example.com', NULL, ?7, '',
            '2026-12-01T00:00:00Z', 1000, 128,
            1, 0, 0, 'Cached',
            1000, 1000
         )",
        rusqlite::params![
            message_id.as_str(),
            account_id.as_str(),
            thread_id.as_str(),
            folder,
            uid,
            format!("<{}@example.com>", message_id.as_str()),
            subject,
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

#[tokio::test]
async fn notification_switches_render_and_persist_offline_immediately() {
    let (root, paths, core, mut state) = state_with_account("ui-notifications").await;
    let account_id = state.active_account().expect("account").account_id.clone();

    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.view();

    let task = state.update(Message::SetNotificationsEnabled(account_id.clone(), false));
    let updated = drive_output(task).await;
    let _ = state.update(updated);
    assert!(!state.snapshot.accounts[0].notifications_enabled);

    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let stored: i64 = conn
        .query_row(
            "SELECT notifications_enabled FROM accounts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )
        .expect("stored account mute");
    assert_eq!(stored, 0);

    let task = state.update(Message::SetGlobalNotificationsEnabled(false));
    let updated = drive_output(task).await;
    let _ = state.update(updated);
    assert!(!state.snapshot.settings.global_notifications_enabled);
    let stored: i64 = conn
        .query_row(
            "SELECT global_notifications_enabled FROM app_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .expect("stored global mute");
    assert_eq!(stored, 0);
    let _ = state.view();

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_preserves_modal_and_switches_message_view() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-modal").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Deep linked",
    );
    let _ = state.update(Message::OpenThread {
        account_id: account_id.clone(),
        thread_id: ThreadId::new_v7(),
    });
    state.window_id = Some(iced::window::Id::unique());
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: account_id.clone(),
            display_name: String::from("Personal"),
            unsent_drafts_count: 1,
            pending_outbox_count: 1,
        },
    ));

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        thread_id.clone(),
    )));
    for msg in drive_all_tasks(task).await {
        let _ = state.update(msg);
    }

    assert!(state.modal.is_some(), "an open modal must stay untouched");
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(state.message_view.account_id.as_ref(), Some(&account_id));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_clears_a_stale_message_view_surface_focus() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-focus").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Received source",
    );
    state.surface = ActiveSurface::MessageView;
    state.surface_focus = Some(SurfaceFocus::MessageView(MessageViewFocus::Reply));

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        thread_id.clone(),
    )));
    drive_until_settled(&mut state, task).await;

    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| detail.messages.iter().any(|message| {
                !matches!(
                    message.standard_folder,
                    StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
                )
            })),
        "the deep-linked thread must load a received source"
    );
    assert!(
        state.surface_focus.is_none(),
        "a deep link into another thread must clear the previous thread's surface stop"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_ignores_deleted_threads_and_only_focuses() {
    let (root, _paths, core, mut state) = state_with_account("ui-deep-link-deleted").await;
    state.window_id = Some(iced::window::Id::unique());
    let surface_before = state.surface;
    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        ThreadId::new_v7(),
    )));
    for msg in drive_all_tasks(task).await {
        let _ = state.update(msg);
    }
    assert_eq!(state.surface, surface_before);
    assert!(state.message_view.thread_id.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_resolves_junk_and_trash_only_threads_to_their_folder() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-disposal").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let junk_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &junk_thread,
        &MessageId::new_v7(),
        "junk",
        "Junk only",
    );
    let trash_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &trash_thread,
        &MessageId::new_v7(),
        "trash",
        "Trash only",
    );

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        junk_thread.clone(),
    )));
    drive_until_settled(&mut state, task).await;
    assert_eq!(state.message_view.folder, StandardFolder::Junk);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&junk_thread));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.messages.is_empty()),
        "a junk-only deep link must load its messages"
    );

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        trash_thread.clone(),
    )));
    drive_until_settled(&mut state, task).await;
    assert_eq!(state.message_view.folder, StandardFolder::Trash);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&trash_thread));
    assert!(
        state
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.messages.is_empty()),
        "a trash-only deep link must load its messages"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_saves_a_dirty_composer_before_opening_the_thread() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &message_id,
        "inbox",
        "Target",
    );

    let create_task = state.update(Message::ComposeRequested);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    let draft_id = state.composer.as_ref().expect("composer").draft_id.clone();
    let _ = state.update(Message::ComposerFieldChanged(
        ComposerField::Subject,
        String::from("Saved by deep link"),
    ));
    assert!(state.composer.as_ref().expect("composer").dirty);

    let save_task = state.handle_deep_link_open(
        account_id.clone(),
        thread_id.clone(),
        StandardFolder::Inbox,
    );
    assert!(state.composer.is_some(), "composer stays while saving");
    assert_eq!(
        state.deep_link_open,
        Some((
            account_id.clone(),
            thread_id.clone(),
            StandardFolder::Inbox
        ))
    );
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);

    assert!(
        state.composer.is_none(),
        "successful save closes the composer"
    );
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert!(state.deep_link_open.is_none());
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let subject: String = conn
        .query_row(
            "SELECT subject FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![draft_id.as_str()],
            |row| row.get(0),
        )
        .expect("saved draft");
    assert_eq!(subject, "Saved by deep link");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_saves_a_dirty_composer_behind_an_open_modal() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-modal-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let target_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &target_thread,
        &MessageId::new_v7(),
        "inbox",
        "Modal target",
    );

    let create_task = state.update(Message::ComposeRequested);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    let draft_id = state.composer.as_ref().expect("composer").draft_id.clone();
    let _ = state.update(Message::ComposerFieldChanged(
        ComposerField::Subject,
        String::from("Saved behind modal"),
    ));
    assert!(state.composer.as_ref().expect("composer").dirty);
    state.modal = Some(ConfirmationModal::for_remove_account(
        AccountRemovalInspection {
            account_id: account_id.clone(),
            display_name: String::from("Personal"),
            unsent_drafts_count: 1,
            pending_outbox_count: 0,
        },
    ));

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        target_thread.clone(),
    )));
    drive_until_settled(&mut state, task).await;

    assert!(state.modal.is_some(), "an open modal must stay untouched");
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(
        state.message_view.thread_id.as_ref(),
        Some(&target_thread)
    );
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let subject: String = conn
        .query_row(
            "SELECT subject FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![draft_id.as_str()],
            |row| row.get(0),
        )
        .expect("dirty draft persisted");
    assert_eq!(subject, "Saved behind modal");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_saves_a_dirty_quick_reply_before_switching_threads() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-quick").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let source_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &source_thread,
        &MessageId::new_v7(),
        "inbox",
        "Source",
    );
    let target_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &target_thread,
        &MessageId::new_v7(),
        "inbox",
        "Target",
    );

    open_thread_with_quick_reply(&mut state, &account_id, &source_thread).await;
    let quick = &mut state.message_view.quick_reply;
    quick.body = text_editor::Content::with_text("Quick draft");
    quick.last_body_text = String::from("Quick draft");
    quick.dirty = true;
    quick.user_edited = true;
    let quick_draft = quick
        .draft
        .as_ref()
        .expect("quick reply draft")
        .draft_id
        .clone();

    let save_task = state.handle_deep_link_open(
        account_id.clone(),
        target_thread.clone(),
        StandardFolder::Inbox,
    );
    assert!(save_task.units() > 0, "dirty quick reply must save first");
    assert_eq!(
        state.message_view.thread_id.as_ref(),
        Some(&source_thread),
        "navigation waits for the save"
    );
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);

    assert_eq!(state.message_view.thread_id.as_ref(), Some(&target_thread));
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let body: String = conn
        .query_row(
            "SELECT body_text FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![quick_draft.as_str()],
            |row| row.get(0),
        )
        .expect("quick reply saved");
    assert_eq!(body, "Quick draft");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn focus_request_foregrounds_without_navigation() {
    let (root, _paths, core, mut state) = state_with_account("ui-deep-link-focus").await;
    let window_id = iced::window::Id::unique();
    state.window_id = Some(window_id);
    let surface_before = state.surface;
    let task = state.update(Message::CoreControl(CoreEvent::FocusRequested));
    let (messages, window_actions) = drive_task_actions(task).await;
    assert!(messages.is_empty());
    assert_eq!(window_actions.len(), 2);
    assert!(matches!(
        window_actions[0],
        iced_runtime::window::Action::Minimize(id, false) if id == window_id
    ));
    assert!(matches!(
        window_actions[1],
        iced_runtime::window::Action::GainFocus(id) if id == window_id
    ));
    assert_eq!(state.surface, surface_before);
    assert!(state.message_view.thread_id.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn open_thread_foregrounds_the_window_alongside_its_lookup() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-window").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Window",
    );
    let window_id = iced::window::Id::unique();
    state.window_id = Some(window_id);
    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        thread_id.clone(),
    )));
    let (messages, window_actions) = drive_task_actions(task).await;

    assert_eq!(window_actions.len(), 2);
    assert!(matches!(
        window_actions[0],
        iced_runtime::window::Action::Minimize(id, false) if id == window_id
    ));
    assert!(matches!(
        window_actions[1],
        iced_runtime::window::Action::GainFocus(id) if id == window_id
    ));
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::DeepLinkThreadResolved(_, resolved, Ok(Some((account, folder))))
            if resolved == &thread_id
                && account == &account_id
                && folder == &StandardFolder::Inbox
    )));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn ipc_dispatch_emits_focus_open_thread_and_ignores_malformed_frames() {
    let (root, _paths, _creds, core) =
        boot_test_core("ui-ipc-dispatch", Ok(()), Ok(())).await;
    let mut control_rx = core
        .take_control_receiver()
        .await
        .expect("control receiver");
    assert_eq!(control_rx.recv().await, Some(CoreEvent::SnapshotReady));

    dispatch_frame(&core, &encode_frame(&LaunchIntent::Focus)).expect("focus frame");
    assert_eq!(control_rx.recv().await, Some(CoreEvent::FocusRequested));

    let thread_id = ThreadId::new_v7();
    dispatch_frame(
        &core,
        &encode_frame(&LaunchIntent::OpenThread(thread_id.clone())),
    )
    .expect("open thread frame");
    assert_eq!(
        control_rx.recv().await,
        Some(CoreEvent::OpenThread(thread_id))
    );

    assert!(dispatch_frame(&core, b"not-json\n").is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), control_rx.recv())
            .await
            .is_err(),
        "a malformed frame must not emit a control event"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_opens_an_inbox_thread_while_the_mailbox_shows_junk() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-junk").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Inbox target",
    );
    state.mailbox.folder = StandardFolder::Junk;

    let _ = state.handle_deep_link_open(
        account_id.clone(),
        thread_id.clone(),
        StandardFolder::Inbox,
    );

    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(state.message_view.folder, StandardFolder::Inbox);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_resolves_a_thread_owned_by_a_non_active_account() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-second-account").await;
    let second = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Second"),
            from_email: String::from("second@example.com"),
            imap_host: String::from("imap.second.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("second@example.com"),
            imap_password: SecretString::new("second-imap"),
            smtp_host: String::from("smtp.second.test"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("second@example.com"),
            smtp_password: SecretString::new("second-smtp"),
        })
        .await
        .expect("add second account");
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &second.account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Second account",
    );

    let task = state.update(Message::CoreControl(CoreEvent::OpenThread(
        thread_id.clone(),
    )));
    drive_until_settled(&mut state, task).await;

    assert_eq!(
        state.message_view.account_id.as_ref(),
        Some(&second.account_id)
    );
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(state.message_view.folder, StandardFolder::Inbox);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_flushes_a_dirty_quick_reply_on_the_same_thread() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-same-quick").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Same thread",
    );

    open_thread_with_quick_reply(&mut state, &account_id, &thread_id).await;
    let quick = &mut state.message_view.quick_reply;
    quick.body = text_editor::Content::with_text("Same-thread draft");
    quick.last_body_text = String::from("Same-thread draft");
    quick.dirty = true;
    quick.user_edited = true;
    let quick_draft = quick
        .draft
        .as_ref()
        .expect("quick reply draft")
        .draft_id
        .clone();

    let save_task = state.handle_deep_link_open(
        account_id.clone(),
        thread_id.clone(),
        StandardFolder::Inbox,
    );
    assert!(save_task.units() > 0, "dirty quick reply must flush first");
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);

    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(state.message_view.folder, StandardFolder::Inbox);
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let body: String = conn
        .query_row(
            "SELECT body_text FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![quick_draft.as_str()],
            |row| row.get(0),
        )
        .expect("quick reply saved");
    assert_eq!(body, "Same-thread draft");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_discards_a_clean_new_composer_and_opens_the_thread() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-clean-composer").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Clean target",
    );

    let create_task = state.update(Message::ComposeRequested);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    let draft_id = state.composer.as_ref().expect("composer").draft_id.clone();

    let discard_task = state.handle_deep_link_open(
        account_id.clone(),
        thread_id.clone(),
        StandardFolder::Inbox,
    );
    let discarded = drive_output(discard_task).await;
    let _ = state.update(discarded);

    assert!(state.composer.is_none());
    assert!(state.deep_link_open.is_none());
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&thread_id));
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![draft_id.as_str()],
            |row| row.get(0),
        )
        .expect("draft count");
    assert_eq!(remaining, 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deep_link_save_failure_keeps_the_composer_and_clears_the_pending_target() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-save-failure").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &thread_id,
        &MessageId::new_v7(),
        "inbox",
        "Never opened",
    );

    let create_task = state.update(Message::ComposeRequested);
    let created = drive_output(create_task).await;
    let _ = state.update(created);
    let draft_id = state.composer.as_ref().expect("composer").draft_id.clone();
    let _ = state.update(Message::ComposerFieldChanged(
        ComposerField::Subject,
        String::from("Failure draft"),
    ));
    let save_seq = state.composer.as_ref().expect("composer").save_seq;

    let _ = state.handle_deep_link_open(
        account_id.clone(),
        thread_id.clone(),
        StandardFolder::Inbox,
    );
    let _ = state.update(Message::ComposerSaved(
        draft_id.clone(),
        save_seq,
        Err(String::from("Save failed")),
    ));

    assert!(state.composer.is_some(), "failure keeps the composer");
    assert_eq!(state.error_banner.as_deref(), Some("Save failed"));
    assert!(state.deep_link_open.is_none());
    assert_eq!(state.surface, ActiveSurface::Composer);

    let retry_task = state.update(Message::ComposerAutoSaveDue(draft_id, save_seq));
    assert!(retry_task.units() > 0, "later save must run");
    let retry_saved = drive_output(retry_task).await;
    let _ = state.update(retry_saved);
    assert!(state.composer.is_some());
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert!(state.message_view.thread_id.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_deep_link_resolution_never_overrides_the_newer_click() {
    let (root, paths, core, mut state) = state_with_account("ui-deep-link-stale").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let stale_thread = ThreadId::new_v7();
    seed_thread_message(
        &paths,
        &account_id,
        &stale_thread,
        &MessageId::new_v7(),
        "inbox",
        "Stale",
    );

    // A newer click already advanced the sequence; the older DB lookup must be ignored.
    state.deep_link_seq = 1;
    let task = state.update(Message::DeepLinkThreadResolved(
        0,
        stale_thread,
        Ok(Some((account_id, StandardFolder::Inbox))),
    ));
    let _ = drive_all_tasks(task).await;
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.message_view.thread_id.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
