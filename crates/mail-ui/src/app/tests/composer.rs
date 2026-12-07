use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::widget::text_editor;
use iced::window;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountSummary, AddAccountRequest, AttachmentId, DraftAttachment, DraftId,
    MessageBodyState, MessageId, SaveDraftRequest, StandardFolder, ThreadDetail, ThreadId,
    ThreadMessageDetail, TlsMode,
};
use mail_core::service::CoreHandle;
use mail_core::storage_paths::AppPaths;

use super::{boot_test_core, drive_output};
use crate::app::composer::{
    ComposerFocus, ComposerOrigin, ComposerSaveStatus, map_composer_key_event,
};
use crate::app::mailbox_list::map_mailbox_row_key_event;
use crate::app::{ActiveSurface, AppState, Message};

fn mailbox_press(key: Key) -> Message {
    let event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    });
    map_mailbox_row_key_event(event, event::Status::Ignored, window::Id::unique())
        .expect("mailbox key event must map")
}

fn surface_press(key: Key) -> Message {
    let event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    });
    crate::app::focus::map_surface_key_event(event, event::Status::Ignored, window::Id::unique())
        .expect("surface key event must map")
}

fn press(key: Key, modifiers: Modifiers) -> Message {
    let event = Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    });
    map_composer_key_event(event, event::Status::Ignored, window::Id::unique())
        .expect("composer key event must map")
}

async fn add_test_account(core: &CoreHandle) -> AccountSummary {
    core.add_account(AddAccountRequest {
        provider_kind: mail_core::domain::ProviderKind::Custom,
        display_name: String::from("Work"),
        from_email: String::from("me@example.com"),
        imap_host: String::from("imap.example.test"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("me@example.com"),
        imap_password: SecretString::new("imap-secret"),
        smtp_host: String::from("smtp.example.test"),
        smtp_port: 465,
        smtp_tls_mode: TlsMode::ImplicitTls,
        smtp_username: String::from("me@example.com"),
        smtp_password: SecretString::new("smtp-secret"),
    })
    .await
    .expect("add account")
}

pub(super) async fn state_with_account(
    label: &str,
) -> (std::path::PathBuf, AppPaths, Arc<CoreHandle>, AppState) {
    let (root, paths, _creds, core) = boot_test_core(label, Ok(()), Ok(())).await;
    add_test_account(&core).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (state, _) = AppState::new(Arc::clone(&core), snapshot);
    (root, paths, core, state)
}

async fn open_and_create(state: &mut AppState) -> DraftId {
    let task = state.update(Message::ComposeRequested);
    let draft_id = state
        .composer
        .as_ref()
        .expect("composer open")
        .draft_id
        .clone();
    let created = drive_output(task).await;
    let _ = state.update(created);
    assert!(!state.composer.as_ref().expect("composer").preparing);
    assert_eq!(
        state.composer.as_ref().expect("composer").origin,
        ComposerOrigin::New
    );
    draft_id
}

#[tokio::test]
async fn composer_debounce_stale_saves_and_back_flush_keep_the_current_edit() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-debounce").await;
    let draft_id = open_and_create(&mut state).await;
    assert_eq!(state.surface, ActiveSurface::Composer);

    let edit_task = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Hello"),
    ));
    assert!(edit_task.units() > 0, "edit must schedule a debounced save");
    let composer = state.composer.as_ref().expect("composer");
    assert!(composer.dirty);
    assert!(composer.user_edited);
    assert_eq!(composer.save_status, ComposerSaveStatus::Dirty);
    let seq = composer.save_seq;

    // A stale timer for an older edit must not start a save.
    assert_eq!(
        state
            .update(Message::ComposerAutoSaveDue(draft_id.clone(), seq - 1))
            .units(),
        0
    );

    let save_task = state.update(Message::ComposerAutoSaveDue(draft_id.clone(), seq));
    assert!(save_task.units() > 0);
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);
    let composer = state.composer.as_ref().expect("composer");
    assert!(!composer.dirty);
    assert_eq!(composer.save_status, ComposerSaveStatus::Saved);

    // A second edit invalidates the previous save result.
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Hello 2"),
    ));
    let account_id = state
        .composer
        .as_ref()
        .expect("composer")
        .account_id
        .clone();
    let stale = state.update(Message::ComposerSaved(
        draft_id.clone(),
        seq,
        Ok(mail_core::domain::LocalDraft {
            draft_id: draft_id.clone(),
            account_id,
            thread_id: None,
            draft_kind: mail_core::domain::DraftKind::Composer,
            sender_identity_id: None,
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: String::from("stale"),
            body_text: String::new(),
            in_reply_to: None,
            references_header: None,
            attachments: Vec::new(),
            updated_at: String::new(),
            updated_at_ms: 0,
        }),
    ));
    assert_eq!(stale.units(), 0, "stale save must not be applied");
    let composer = state.composer.as_ref().expect("composer");
    assert!(composer.dirty, "newer edit must stay dirty");
    assert_eq!(composer.subject, "Hello 2");

    // Save the current edit, then Back transitions without discarding.
    let seq = composer.save_seq;
    let save_task = state.update(Message::ComposerAutoSaveDue(draft_id.clone(), seq));
    let saved = drive_output(save_task).await;
    let _ = state.update(saved);
    let _ = state.update(Message::ComposerBack);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert_eq!(loaded.subject, "Hello 2");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn unedited_new_draft_is_discarded_on_close_and_dirty_draft_is_flushed() {
    // Unedited Compose leaves no row after close.
    let (root, paths, core, mut state) = state_with_account("ui-composer-close").await;
    let _ = open_and_create(&mut state).await;
    let win = window::Id::unique();
    let close_task = state.update(Message::CloseRequested(win));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(
        count_drafts(&paths),
        0,
        "unedited new draft must not persist"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;

    // A dirty draft flushes its subject before shutdown.
    let (root, paths, core, mut state) = state_with_account("ui-composer-close-dirty").await;
    let draft_id = open_and_create(&mut state).await;
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Keep me"),
    ));
    let win = window::Id::unique();
    let close_task = state.update(Message::CloseRequested(win));
    let out = drive_output(close_task).await;
    assert!(matches!(out, Message::ShutdownCompleted(_, Ok(_))));
    assert_eq!(draft_subject(&paths, &draft_id).as_deref(), Some("Keep me"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = core;
}

fn count_drafts(paths: &AppPaths) -> i64 {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| row.get(0))
        .expect("count drafts")
}

fn draft_subject(paths: &AppPaths, draft_id: &DraftId) -> Option<String> {
    let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
    conn.query_row(
        "SELECT subject FROM local_drafts WHERE draft_id = ?1",
        rusqlite::params![draft_id.as_str()],
        |row| row.get(0),
    )
    .ok()
}

#[tokio::test]
async fn drafts_folder_lists_reopens_and_discards_local_drafts() {
    let (root, _paths, core, mut state) = state_with_account("ui-drafts-folder").await;
    let identity_id = state
        .active_account()
        .expect("account")
        .sender_identities
        .iter()
        .find(|identity| identity.is_default)
        .expect("default identity")
        .identity_id
        .clone();
    let draft_id = open_and_create(&mut state).await;
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Draft subject"),
    ));
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::To,
        String::from("you@example.com"),
    ));
    let _ = state.update(Message::ComposerBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('B'),
    )));
    let save_task = state.update(Message::ComposerAutoSaveDue(
        draft_id.clone(),
        state.composer.as_ref().expect("composer").save_seq,
    ));
    let _ = state.update(drive_output(save_task).await);

    state.composer = None;
    state.surface = ActiveSurface::MailboxList;
    state.mailbox.folder = StandardFolder::Drafts;
    let task = state.reload_draft_page_task();
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(state.mailbox.draft_page.total_count, 1);
    let row = &state.mailbox.draft_page.rows[0];
    assert_eq!(row.draft_id, draft_id);
    let _ = state.view();

    let task = state.update(Message::ActivateDraft(draft_id.clone()));
    let loaded = drive_output(task).await;
    let _ = state.update(loaded);
    assert_eq!(state.surface, ActiveSurface::Composer);
    let composer = state.composer.as_ref().expect("composer");
    assert!(!composer.preparing);
    assert_eq!(composer.origin, ComposerOrigin::Reopened);
    assert_eq!(composer.from_identity.as_ref(), Some(&identity_id));
    assert_eq!(composer.to_text, "you@example.com");
    assert_eq!(composer.subject, "Draft subject");
    assert_eq!(composer.body.text(), "B");

    let _ = state.update(Message::ComposerBack);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    let task = state.update(Message::DiscardDraftRequested(draft_id.clone()));
    let discarded = drive_output(task).await;
    let _ = state.update(discarded);
    assert_eq!(state.mailbox.draft_page.total_count, 0);
    assert_eq!(state.mailbox.folder_counts.drafts, 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn message_view_reply_reply_all_and_forward_open_composer_and_empty_thread_banners() {
    use mail_core::domain::{MessageBodyState, ThreadDetail, ThreadId, ThreadMessageDetail};

    let (root, _paths, core, mut state) = state_with_account("ui-composer-entry").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = mail_core::domain::MessageId::new_v7();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id.clone());
    state.message_view.detail = Some(ThreadDetail {
        thread_id: thread_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        subject: String::from("Thread"),
        is_unread: false,
        is_starred: false,
        messages: vec![ThreadMessageDetail {
            message_id: message_id.clone(),
            account_id: account_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Alice"),
            from_address: String::from("alice@example.com"),
            to_addresses: vec![String::from("me@example.com")],
            cc_addresses: Vec::new(),
            subject: String::from("Thread"),
            snippet: String::new(),
            received_at: String::from("2026-12-01T00:00:00Z"),
            received_at_ms: 1000,
            is_unread: false,
            is_starred: false,
            has_attachments: false,
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Body"),
            raw_plain: Some(String::from("Body")),
            raw_html: None,
            attachments: Vec::new(),
        }],
    });

    let _ = state.update(Message::ReplyFromMessageView);
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert_eq!(
        state.composer.as_ref().expect("composer").return_to,
        ActiveSurface::MessageView
    );
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    let _ = state.update(Message::ReplyAllFromMessageView);
    assert_eq!(state.surface, ActiveSurface::Composer);
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    let _ = state.update(Message::ForwardFromMessageView);
    assert_eq!(state.surface, ActiveSurface::Composer);
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    if let Some(detail) = state.message_view.detail.as_mut() {
        detail.messages.clear();
    }
    let _ = state.update(Message::ReplyFromMessageView);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert!(state.error_banner.is_some(), "empty thread shows a banner");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn message_view_reply_reply_all_and_forward_drive_real_prefill() {
    let (root, paths, core, mut state) = state_with_account("ui-composer-prefill").await;
    let account = state.active_account().expect("account").clone();
    let account_id = account.account_id.clone();
    let own_address = account.sender_identities[0].email_address.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let sent_message_id = MessageId::new_v7();
    let to_json = format!("[\"{own_address}\", \"team@example.com\"]");

    {
        let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'Thread subject', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
            rusqlite::params![thread_id.as_str(), account_id.as_str()],
        )
        .expect("insert thread");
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
                ?1, ?2, ?3, 'inbox',
                'INBOX', 1, 9,
                'ui-source@example.com', NULL, '[\"ui-root@example.com\"]',
                'Alice', 'alice@example.com', ?4, '[\"boss@example.com\"]',
                ?5, 'first@example.com, second@example.com', 'Thread subject', 'Snippet',
                '2026-12-01T00:00:00Z', 1000, 512,
                0, 0, 0, 'Cached',
                1000, 1000
             )",
            rusqlite::params![
                message_id.as_str(),
                account_id.as_str(),
                thread_id.as_str(),
                &to_json,
                &own_address,
            ],
        )
        .expect("insert message");
        conn.execute(
            "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
             VALUES (?1, NULL, 'Thread body.', 1000)",
            rusqlite::params![message_id.as_str()],
        )
        .expect("insert body");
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
                ?1, ?2, ?3, 'sent',
                'Sent', 1, 10,
                'ui-sent@example.com', NULL, '[]',
                'Me', ?4, '[\"sent-target@example.com\"]', '[]',
                NULL, NULL, 'Sent newer subject', 'Sent newer snippet',
                '2026-12-01T00:00:02Z', 2000, 512,
                0, 0, 0, 'Cached',
                2000, 2000
             )",
            rusqlite::params![
                sent_message_id.as_str(),
                account_id.as_str(),
                thread_id.as_str(),
                &own_address,
            ],
        )
        .expect("insert sent message");
        conn.execute(
            "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
             VALUES (?1, NULL, 'Sent newer body.', 2000)",
            rusqlite::params![sent_message_id.as_str()],
        )
        .expect("insert sent body");
    }

    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id.clone());
    state.message_view.thread_id = Some(thread_id.clone());
    state.message_view.detail = Some(ThreadDetail {
        thread_id: thread_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Work"),
        subject: String::from("Thread subject"),
        is_unread: false,
        is_starred: false,
        messages: vec![
            ThreadMessageDetail {
                message_id: message_id.clone(),
                account_id: account_id.clone(),
                standard_folder: StandardFolder::Inbox,
                from_name: String::from("Alice"),
                from_address: String::from("alice@example.com"),
                to_addresses: vec![own_address.clone(), String::from("team@example.com")],
                cc_addresses: vec![String::from("boss@example.com")],
                subject: String::from("Thread subject"),
                snippet: String::from("Snippet"),
                received_at: String::from("2026-12-01T00:00:00Z"),
                received_at_ms: 1000,
                is_unread: false,
                is_starred: false,
                has_attachments: false,
                body_state: MessageBodyState::Cached,
                body_plain: String::from("Thread body."),
                raw_plain: Some(String::from("Thread body.")),
                raw_html: None,
                attachments: Vec::new(),
            },
            ThreadMessageDetail {
                message_id: sent_message_id.clone(),
                account_id: account_id.clone(),
                standard_folder: StandardFolder::Sent,
                from_name: String::from("Me"),
                from_address: own_address.clone(),
                to_addresses: vec![String::from("sent-target@example.com")],
                cc_addresses: Vec::new(),
                subject: String::from("Sent newer subject"),
                snippet: String::from("Sent newer snippet"),
                received_at: String::from("2026-12-01T00:00:02Z"),
                received_at_ms: 2000,
                is_unread: false,
                is_starred: false,
                has_attachments: false,
                body_state: MessageBodyState::Cached,
                body_plain: String::from("Sent newer body."),
                raw_plain: Some(String::from("Sent newer body.")),
                raw_html: None,
                attachments: Vec::new(),
            },
        ],
    });

    let created = drive_output(state.update(Message::ReplyFromMessageView)).await;
    let _ = state.update(created);
    let reply_id = state
        .composer
        .as_ref()
        .expect("reply composer")
        .draft_id
        .clone();
    let reply = core
        .load_draft(&reply_id)
        .await
        .expect("load reply")
        .expect("reply draft");
    assert_eq!(reply.to_addrs, vec!["first@example.com"]);
    assert_eq!(reply.in_reply_to.as_deref(), Some("ui-source@example.com"));
    assert_eq!(
        reply.references_header.as_deref(),
        Some("ui-root@example.com ui-source@example.com")
    );
    core.discard_draft(&reply_id).await.expect("discard reply");
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    let created = drive_output(state.update(Message::ReplyAllFromMessageView)).await;
    let _ = state.update(created);
    let reply_all_id = state
        .composer
        .as_ref()
        .expect("reply all composer")
        .draft_id
        .clone();
    let reply_all = core
        .load_draft(&reply_all_id)
        .await
        .expect("load reply all")
        .expect("reply all draft");
    assert_eq!(
        reply_all.to_addrs,
        vec![
            "first@example.com",
            "second@example.com",
            "team@example.com"
        ]
    );
    assert_eq!(reply_all.cc_addrs, vec!["boss@example.com"]);
    core.discard_draft(&reply_all_id)
        .await
        .expect("discard reply all");
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    let created = drive_output(state.update(Message::ForwardFromMessageView)).await;
    let _ = state.update(created);
    let forward_id = state
        .composer
        .as_ref()
        .expect("forward composer")
        .draft_id
        .clone();
    let forward = core
        .load_draft(&forward_id)
        .await
        .expect("load forward")
        .expect("forward draft");
    assert!(forward.to_addrs.is_empty());
    assert!(forward.in_reply_to.is_none());
    // Forward uses the newest message, which here is the Sent copy, not the received one.
    assert_eq!(forward.subject, "Fwd: Sent newer subject");
    assert!(forward.body_text.contains("Sent newer body."));
    assert!(!forward.body_text.contains("Thread body."));
    core.discard_draft(&forward_id)
        .await
        .expect("discard forward");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_body_action_applies_insert_and_schedules_save_only_on_text_change() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-body-edit").await;
    open_and_create(&mut state).await;

    let insert_task = state.update(Message::ComposerBodyAction(text_editor::Action::Edit(
        text_editor::Edit::Insert('H'),
    )));
    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.body.text(), "H");
    assert!(composer.body_touched);
    assert!(composer.user_edited);
    assert!(composer.dirty);
    assert!(insert_task.units() > 0, "body change must schedule a save");

    let save_seq = composer.save_seq;
    let move_task = state.update(Message::ComposerBodyAction(text_editor::Action::SelectAll));
    assert_eq!(move_task.units(), 0, "selection must not schedule a save");
    assert_eq!(
        state.composer.as_ref().expect("composer").save_seq,
        save_seq
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_save_error_keeps_dirty_status_and_sets_banner() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-save-error").await;
    open_and_create(&mut state).await;
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Unsaved subject"),
    ));
    let composer = state.composer.as_ref().expect("composer");
    let draft_id = composer.draft_id.clone();
    let seq = composer.save_seq;

    let _ = state.update(Message::ComposerSaved(
        draft_id.clone(),
        seq,
        Err(String::from("Save failed")),
    ));
    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.subject, "Unsaved subject");
    assert!(composer.dirty);
    assert_eq!(composer.save_status, ComposerSaveStatus::Dirty);
    assert_eq!(state.error_banner.as_deref(), Some("Save failed"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_renders_missing_attachment_row_without_panicking() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-missing-blob").await;
    open_and_create(&mut state).await;
    if let Some(composer) = state.composer.as_mut() {
        composer.attachments.push(DraftAttachment {
            attachment_id: AttachmentId::new_v7(),
            filename: String::from("missing-report.pdf"),
            mime_type: String::from("application/pdf"),
            size_bytes: 128,
            blob_path: String::new(),
            blob_available: false,
        });
    }
    let _ = state.view();

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn draft_row_keyboard_focus_toggle_and_activation_work() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-draft-row-keys").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    let draft_id = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id),
            mail_core::domain::DraftPrefill::Compose,
        )
        .await
        .expect("draft")
        .draft_id;
    state.mailbox.folder = StandardFolder::Drafts;
    let loaded = drive_output(state.reload_draft_page_task()).await;
    let _ = state.update(loaded);
    assert_eq!(state.mailbox.draft_page.rows.len(), 1);

    let _ = state.update(mailbox_press(Key::Named(Named::ArrowDown)));
    assert_eq!(state.mailbox.focused_draft_row.as_ref(), Some(&draft_id));
    let _ = state.update(surface_press(Key::Named(Named::Space)));
    assert_eq!(state.surface, ActiveSurface::Composer);

    let _ = state.update(Message::ComposerBack);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    let _ = state.update(mailbox_press(Key::Named(Named::ArrowDown)));
    let _ = state.update(mailbox_press(Key::Named(Named::ArrowRight)));
    assert!(state.mailbox.focused_draft_discard);
    let discard_task = state.update(surface_press(Key::Named(Named::Enter)));
    let discarded = drive_output(discard_task).await;
    let _ = state.update(discarded);
    assert!(state.mailbox.draft_page.rows.is_empty());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_double_back_dispatches_one_discard() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-double-back").await;
    open_and_create(&mut state).await;

    let first = state.update(Message::ComposerBack);
    assert!(first.units() > 0);
    let second = state.update(Message::ComposerBack);
    assert_eq!(second.units(), 0, "second Back must not dispatch a discard");
    assert!(state.composer.as_ref().expect("composer").pending_exit);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reselecting_the_seeded_identity_does_not_create_an_edited_blank_draft() {
    let (root, paths, core, mut state) = state_with_account("ui-composer-same-identity").await;
    open_and_create(&mut state).await;
    let identity_id = state
        .composer
        .as_ref()
        .expect("composer")
        .from_identity
        .clone()
        .expect("seeded identity");

    let task = state.update(Message::ComposerIdentitySelected(identity_id));
    assert_eq!(task.units(), 0, "same identity must not schedule a save");
    let composer = state.composer.as_ref().expect("composer");
    assert!(!composer.user_edited);
    assert!(!composer.dirty);

    let back_task = state.update(Message::ComposerBack);
    let discarded = drive_output(back_task).await;
    let _ = state.update(discarded);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert_eq!(
        count_drafts(&paths),
        0,
        "never-edited draft must leave no row"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_create_failure_banners_and_returns_to_previous_surface() {
    let (root, paths, core, mut state) = state_with_account("ui-composer-create-fail").await;
    let _create_task = state.open_composer(None, mail_core::domain::DraftPrefill::Compose);
    let draft_id = state
        .composer
        .as_ref()
        .expect("composer open")
        .draft_id
        .clone();
    assert_eq!(state.surface, ActiveSurface::Composer);

    let _ = state.update(Message::ComposerDraftCreated(
        draft_id,
        Err(String::from("Attachment unavailable offline")),
    ));
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.composer.is_none());
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Attachment unavailable offline")
    );
    assert_eq!(count_drafts(&paths), 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_back_waits_for_in_flight_discard_result() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-discard-wait").await;
    let draft_id = open_and_create(&mut state).await;
    let discard_task = state.update(Message::ComposerDiscardRequested);
    assert!(discard_task.units() > 0);
    assert!(state.composer.as_ref().expect("composer").discarding);

    let back_task = state.update(Message::ComposerBack);
    assert_eq!(
        back_task.units(),
        0,
        "Back must wait for the discard result"
    );
    assert_eq!(state.surface, ActiveSurface::Composer);

    let _ = state.update(Message::ComposerDiscarded(draft_id, true, Ok(())));
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn late_composer_discarded_result_does_not_close_new_composer() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-late-discard").await;
    let old_draft_id = open_and_create(&mut state).await;
    let _ = state.update(Message::ComposerBack);
    let new_task = state.open_composer(None, mail_core::domain::DraftPrefill::Compose);
    let new_draft_id = state
        .composer
        .as_ref()
        .expect("new composer")
        .draft_id
        .clone();
    assert_ne!(old_draft_id, new_draft_id);
    let _ = new_task;

    let _ = state.update(Message::ComposerDiscarded(old_draft_id, true, Ok(())));
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert_eq!(
        state.composer.as_ref().expect("composer").draft_id,
        new_draft_id
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_back_with_unsaved_edit_saves_then_exits() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-back-save").await;
    let draft_id = open_and_create(&mut state).await;
    let _ = state.update(Message::ComposerFieldChanged(
        crate::app::ComposerField::Subject,
        String::from("Back saves this"),
    ));

    let back_task = state.update(Message::ComposerBack);
    let saved = drive_output(back_task).await;
    let _ = state.update(saved);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert_eq!(loaded.subject, "Back saves this");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_tab_moves_focus_and_enter_activates_cc_toggle_and_back() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-focus").await;
    open_and_create(&mut state).await;
    assert!(state.composer.as_ref().expect("composer").focus.is_none());

    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::Back)
    );

    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::From)
    );

    let to_task = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::To)
    );
    assert!(
        to_task.units() > 0,
        "focusing To must dispatch operation::focus"
    );

    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::CcToggle)
    );

    let _ = state.update(press(Key::Named(Named::Enter), Modifiers::default()));
    assert!(state.composer.as_ref().expect("composer").show_cc);

    state.composer.as_mut().expect("composer").focus = Some(ComposerFocus::Back);
    let back_task = state.update(press(Key::Named(Named::Space), Modifiers::default()));
    let discarded = drive_output(back_task).await;
    let _ = state.update(discarded);
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_view_renders_scrollable_middle_at_minimum_window_with_long_attachments() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-min-layout").await;
    open_and_create(&mut state).await;
    if let Some(composer) = state.composer.as_mut() {
        for index in 0..8 {
            composer.attachments.push(DraftAttachment {
                attachment_id: AttachmentId::new_v7(),
                filename: format!(
                    "{}-{index}.pdf",
                    "very-long-attachment-filename-that-must-not-push-remove".repeat(4)
                ),
                mime_type: String::from("application/pdf"),
                size_bytes: 1024,
                blob_path: String::new(),
                blob_available: true,
            });
        }
    }

    let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));
    let _ = state.view();

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_save_rejects_account_mismatch_without_dropping_text() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-mismatch").await;
    let draft_id = open_and_create(&mut state).await;
    let account_id = state
        .composer
        .as_ref()
        .expect("composer")
        .account_id
        .clone();
    let result = core
        .save_draft(SaveDraftRequest {
            draft_id: draft_id.clone(),
            account_id: AccountId::new_v7(),
            sender_identity_id: None,
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: String::from("lost?"),
            body_text: String::from("keep"),
        })
        .await;
    assert!(result.is_err());
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert_eq!(loaded.subject, "");
    assert_eq!(loaded.account_id, account_id);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_send_validates_preserves_the_draft_and_clears_on_success() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-send").await;
    let draft_id = open_and_create(&mut state).await;

    state.composer.as_mut().expect("composer").save_status = ComposerSaveStatus::Saving;
    assert_eq!(
        state.update(Message::ComposerSend).units(),
        0,
        "Send stays disabled while a save is in flight"
    );
    assert!(!state.composer.as_ref().expect("composer").sending);
    state.composer.as_mut().expect("composer").save_status = ComposerSaveStatus::Dirty;

    state.composer.as_mut().expect("composer").to_text = String::from("not-an-address");
    let task = state.update(Message::ComposerSend);
    assert!(task.units() > 0);
    assert!(state.composer.as_ref().expect("composer").sending);
    let result = drive_output(task).await;
    let _ = state.update(result);
    assert_eq!(state.error_banner.as_deref(), Some("Invalid To"));
    assert!(
        state.composer.is_some(),
        "invalid Send keeps the draft open"
    );
    assert!(!state.composer.as_ref().expect("composer").sending);
    assert!(core.load_draft(&draft_id).await.expect("load").is_some());

    let composer = state.composer.as_mut().expect("composer");
    composer.to_text = String::from("to@example.test");
    composer.subject = String::from("Outbox subject");
    let task = state.update(Message::ComposerSend);
    assert!(state.composer.as_ref().expect("composer").sending);
    let result = drive_output(task).await;
    let _ = state.update(result);
    assert!(
        state.composer.is_none(),
        "accepted send clears the Composer"
    );
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(core.load_draft(&draft_id).await.expect("load").is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_send_is_keyboard_reachable_and_busy_blocks_resurrection() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-send-busy").await;
    let _draft_id = open_and_create(&mut state).await;

    let composer = state.composer.as_mut().expect("composer");
    composer.to_text = String::from("to@example.test");
    composer.focus = Some(ComposerFocus::Send);
    let task = state.update(Message::ComposerActivateFocus);
    assert!(task.units() > 0, "focused Send must dispatch");
    assert!(state.composer.as_ref().expect("composer").sending);

    assert_eq!(
        state
            .update(Message::ComposerFieldChanged(
                crate::app::ComposerField::Subject,
                String::from("blocked"),
            ))
            .units(),
        0
    );
    assert_eq!(
        state.composer.as_ref().expect("composer").subject,
        "",
        "edits are refused while sending"
    );
    assert_eq!(state.update(Message::ComposerBack).units(), 0);
    assert!(state.composer.is_some());
    assert_eq!(state.update(Message::ComposerDiscardRequested).units(), 0);
    assert_eq!(state.update(Message::ComposerAttachRequested).units(), 0);
    assert!(state.composer.is_some());

    let result = drive_output(task).await;
    let _ = state.update(result);
    assert!(state.composer.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_send_is_blocked_while_attachment_ops_are_in_flight() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-attachment-busy").await;
    let draft_id = open_and_create(&mut state).await;

    let source = root.join("attach.txt");
    std::fs::write(&source, b"attachment-bytes").expect("write attachment");
    let composer = state.composer.as_mut().expect("composer");
    let seq = composer.attachment_seq;
    composer.to_text = String::from("to@example.test");

    let add_task = state.update(Message::ComposerAttachmentPicked(
        draft_id.clone(),
        seq,
        Some(source),
    ));
    assert!(add_task.units() > 0, "attachment add must start a task");
    assert_eq!(state.composer.as_ref().expect("composer").attachment_ops, 1);
    assert_eq!(
        state.update(Message::ComposerSend).units(),
        0,
        "Send stays disabled while an attachment add is in flight"
    );
    assert!(!state.composer.as_ref().expect("composer").sending);

    let added = drive_output(add_task).await;
    let _ = state.update(added);
    let composer = state.composer.as_ref().expect("composer");
    assert_eq!(composer.attachment_ops, 0);
    assert_eq!(composer.attachments.len(), 1);
    let attachment_id = composer.attachments[0].attachment_id.clone();

    let remove_task = state.update(Message::ComposerRemoveAttachment(attachment_id));
    assert!(
        remove_task.units() > 0,
        "attachment remove must start a task"
    );
    assert_eq!(state.composer.as_ref().expect("composer").attachment_ops, 1);
    assert_eq!(
        state.update(Message::ComposerSend).units(),
        0,
        "Send stays disabled while an attachment remove is in flight"
    );

    let removed = drive_output(remove_task).await;
    let _ = state.update(removed);
    assert_eq!(state.composer.as_ref().expect("composer").attachment_ops, 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_send_is_reachable_by_tab_and_activates_with_enter_and_space() {
    let (root, _paths, core, mut state) = state_with_account("ui-composer-send-focus").await;
    open_and_create(&mut state).await;
    {
        let composer = state.composer.as_mut().expect("composer");
        composer.to_text = String::from("to@example.test");
        composer.save_status = ComposerSaveStatus::Dirty;
    }

    let order = [
        ComposerFocus::Back,
        ComposerFocus::From,
        ComposerFocus::To,
        ComposerFocus::CcToggle,
        ComposerFocus::BccToggle,
        ComposerFocus::Subject,
        ComposerFocus::Body,
        ComposerFocus::Attach,
        ComposerFocus::Discard,
        ComposerFocus::Send,
    ];
    for expected in order {
        let _ = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
        assert_eq!(
            state.composer.as_ref().expect("composer").focus,
            Some(expected)
        );
    }

    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::SHIFT));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::Discard)
    );
    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::default()));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::Send)
    );

    let task = state.update(press(Key::Named(Named::Enter), Modifiers::default()));
    assert!(task.units() > 0, "Enter on Send must dispatch");
    assert!(state.composer.as_ref().expect("composer").sending);
    let result = drive_output(task).await;
    let _ = state.update(result);
    assert!(state.composer.is_none());

    open_and_create(&mut state).await;
    {
        let composer = state.composer.as_mut().expect("composer");
        composer.to_text = String::from("to@example.test");
        composer.save_status = ComposerSaveStatus::Dirty;
    }
    let _ = state.update(press(Key::Named(Named::Tab), Modifiers::SHIFT));
    assert_eq!(
        state.composer.as_ref().expect("composer").focus,
        Some(ComposerFocus::Send)
    );
    let task = state.update(press(Key::Named(Named::Space), Modifiers::default()));
    assert!(task.units() > 0, "Space on Send must dispatch");
    assert!(state.composer.as_ref().expect("composer").sending);
    let result = drive_output(task).await;
    let _ = state.update(result);
    assert!(state.composer.is_none());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
