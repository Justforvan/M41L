use std::sync::Arc;

use super::{StubImap, StubSmtp, valid_icloud_request};
use crate::credentials::InMemoryCredentialStore;
use crate::domain::{
    AccountId, AttachmentId, DraftAttachment, DraftId, DraftKind, DraftListQuery, DraftPrefill,
    MailboxScope, MessageId, SaveDraftRequest, ThreadId,
};
use crate::error::CoreError;
use crate::service::CoreHandle;
use crate::storage_paths::AppPaths;

fn temp_paths(label: &str) -> (std::path::PathBuf, AppPaths) {
    let root = std::env::temp_dir().join(format!("m41l-drafts-{label}-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    (root, paths)
}

async fn boot_at(paths: AppPaths) -> Arc<CoreHandle> {
    Arc::new(
        CoreHandle::boot_with_ports(
            paths,
            Arc::new(InMemoryCredentialStore::new()),
            Arc::new(StubImap::ok()),
            Arc::new(StubSmtp::ok()),
        )
        .await
        .expect("boot core"),
    )
}

async fn boot(label: &str) -> (std::path::PathBuf, AppPaths, Arc<CoreHandle>) {
    let (root, paths) = temp_paths(label);
    let core = boot_at(paths.clone()).await;
    (root, paths, core)
}

async fn attach_file(
    core: &CoreHandle,
    root: &std::path::Path,
    draft_id: &DraftId,
    name: &str,
    bytes: &[u8],
) -> DraftAttachment {
    let path = root.join(name);
    std::fs::write(&path, bytes).expect("write attachment source");
    core.add_draft_attachment_from_path(draft_id, path)
        .await
        .expect("add draft attachment")
}

#[allow(clippy::too_many_arguments)]
async fn seed_thread_with_message(
    core: &CoreHandle,
    account_id: &AccountId,
    label: &str,
    reply_to: Option<&str>,
    to_json: &str,
    cc_json: &str,
    has_attachments: bool,
    with_remote_coords: bool,
) -> (ThreadId, MessageId) {
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let acct = account_id.as_str().to_owned();
    let tid = thread_id.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    let reply_to = reply_to.map(str::to_owned);
    let to_json = to_json.to_owned();
    let cc_json = cc_json.to_owned();
    let subject = format!("{label} subject");
    let guard = core.store.lock().await;
    let store = guard.as_ref().expect("store");
    store
        .write_immediate("seed_draft_source", move |conn| {
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                rusqlite::params![&tid, &acct, &subject],
            )?;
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
                    ?4, ?5, ?6,
                    'source@example.com', NULL, '[\"root@example.com\"]',
                    'Alice', 'alice@example.com', ?7, ?8,
                    'hello@m41domain.example', ?9, ?10, 'Source snippet',
                    '2026-12-01T00:00:00Z', 1000, 512,
                    0, 0, ?11, 'Cached',
                    1000, 1000
                 )",
                rusqlite::params![
                    &mid,
                    &acct,
                    &tid,
                    if with_remote_coords { Some("INBOX") } else { None },
                    if with_remote_coords { Some(1_i64) } else { None },
                    if with_remote_coords { Some(7_i64) } else { None },
                    &to_json,
                    &cc_json,
                    &reply_to,
                    &subject,
                    i64::from(has_attachments),
                ],
            )?;
            conn.execute(
                "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                 VALUES (?1, NULL, 'Source plain body.', 1000)",
                rusqlite::params![mid],
            )?;
            Ok(())
        })
        .await
        .expect("seed source message");
    (thread_id, message_id)
}

#[allow(clippy::too_many_arguments)]
async fn append_thread_message(
    core: &CoreHandle,
    account_id: &AccountId,
    thread_id: &ThreadId,
    folder: &str,
    rfc_message_id: &str,
    from_address: &str,
    subject: &str,
    received_at_ms: i64,
    uid: i64,
) {
    let message_id = MessageId::new_v7();
    let acct = account_id.as_str().to_owned();
    let tid = thread_id.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    let folder = folder.to_owned();
    let rfc = rfc_message_id.to_owned();
    let from = from_address.to_owned();
    let subject = subject.to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("append_thread_message", move |conn| {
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
                    'Sender', ?7, '[]', '[]',
                    'hello@m41domain.example', NULL, ?8, '',
                    '2026-12-02T00:00:00Z', ?9, 64,
                    0, 0, 0, 'Cached',
                    ?9, ?9
                 )",
                rusqlite::params![
                    &mid,
                    &acct,
                    &tid,
                    &folder,
                    uid,
                    &rfc,
                    &from,
                    &subject,
                    received_at_ms
                ],
            )?;
            conn.execute(
                "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                 VALUES (?1, NULL, 'Body.', ?2)",
                rusqlite::params![mid, received_at_ms],
            )?;
            Ok(())
        })
        .await
        .expect("append thread message");
}

#[tokio::test]
async fn quick_reply_seeds_from_the_newest_visible_received_message() {
    let (root, _paths, core) = boot("quick-reply-source-order").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let (thread_id, _old_source) = seed_thread_with_message(
        &core,
        &account_id,
        "Older inbox",
        None,
        "[\"hello@m41domain.example\"]",
        "[]",
        false,
        false,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &thread_id,
        "inbox",
        "newer-inbox@example.com",
        "bob@example.com",
        "Newer inbox",
        2000,
        8,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &thread_id,
        "trash",
        "newer-trash@example.com",
        "carol@example.com",
        "Newer trash",
        3000,
        9,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &thread_id,
        "sent",
        "newer-sent@example.com",
        "hello@m41domain.example",
        "Newer sent",
        4000,
        10,
    )
    .await;

    let created = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id)
        .await
        .expect("quick reply");
    assert_eq!(created.subject, "Re: Newer inbox");
    assert_eq!(created.to_addrs, vec!["bob@example.com"]);
    assert_eq!(
        created.in_reply_to.as_deref(),
        Some("newer-inbox@example.com"),
        "Trash and Sent messages must not become the source"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn compose_prefill_is_blank_with_default_identity_and_requires_an_account() {
    let (root, _paths, core) = boot("compose-seed").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let default_identity = account
        .sender_identities
        .iter()
        .find(|identity| identity.is_default)
        .expect("default identity")
        .identity_id
        .clone();

    let draft = core
        .create_draft(
            DraftId::new_v7(),
            Some(account.account_id.clone()),
            DraftPrefill::Compose,
        )
        .await
        .expect("compose draft");
    assert_eq!(draft.draft_kind, DraftKind::Composer);
    assert!(draft.thread_id.is_none());
    assert!(draft.to_addrs.is_empty());
    assert!(draft.cc_addrs.is_empty());
    assert!(draft.bcc_addrs.is_empty());
    assert!(draft.subject.is_empty());
    assert!(draft.body_text.is_empty());
    assert!(draft.attachments.is_empty());
    assert_eq!(draft.sender_identity_id, Some(default_identity));
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);

    let (root, _paths, empty_core) = boot("compose-no-account").await;
    let err = empty_core
        .create_draft(DraftId::new_v7(), None, DraftPrefill::Compose)
        .await
        .expect_err("compose without an account must fail");
    assert_eq!(err, CoreError::Validation("No account available"));
    empty_core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn create_draft_rejects_existing_id_without_touching_existing_blobs() {
    let (root, paths, core) = boot("create-existing-id").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("original draft");
    let attachment = attach_file(&core, &root, &draft_id, "original.txt", b"original-bytes").await;
    let blob_path = paths.draft_blob_path(&account_id, &draft_id, &attachment.attachment_id);
    assert!(blob_path.exists());

    let err = core
        .create_draft(
            draft_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Compose,
        )
        .await
        .expect_err("existing draft id must be rejected");
    assert_eq!(err, CoreError::Validation("Draft already exists"));
    assert!(blob_path.exists(), "existing draft blob must be preserved");
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load original")
        .expect("original draft");
    assert_eq!(loaded.attachments.len(), 1);
    assert!(loaded.attachments[0].blob_available);
    assert_eq!(
        paths
            .read_draft_blob_verified(&account_id, &draft_id, &attachment.attachment_id)
            .expect("read blob")
            .expect("blob present"),
        b"original-bytes"
    );

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn add_draft_attachment_from_path_persists_metadata_and_bytes() {
    let (root, paths, core) = boot("attach-from-path").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("draft");

    let attachment = attach_file(&core, &root, &draft_id, "notes.txt", b"hello attachment").await;
    assert_eq!(attachment.filename, "notes.txt");
    assert_eq!(attachment.size_bytes, 16);
    assert_eq!(attachment.mime_type, "text/plain");
    assert!(attachment.blob_available);
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load draft")
        .expect("draft");
    assert_eq!(loaded.attachments.len(), 1);
    assert_eq!(loaded.attachments[0].filename, "notes.txt");
    assert_eq!(loaded.attachments[0].mime_type, "text/plain");
    assert!(loaded.attachments[0].blob_available);
    assert_eq!(
        paths
            .read_draft_blob_verified(&account_id, &draft_id, &attachment.attachment_id)
            .expect("read draft blob")
            .expect("draft blob"),
        b"hello attachment"
    );

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn add_draft_attachments_from_message_appends_every_cached_attachment() {
    let (root, paths, core) = boot("draft-add-from-message").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let (_thread_id, message_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Attach source",
        None,
        "[]",
        "[]",
        true,
        true,
    )
    .await;

    let first_id = AttachmentId::new_v7();
    let second_id = AttachmentId::new_v7();
    for (attachment_id, filename, bytes, mime_type) in [
        (
            &first_id,
            "first.txt",
            b"first-bytes".as_slice(),
            "text/plain",
        ),
        (
            &second_id,
            "second.pdf",
            b"second-bytes".as_slice(),
            "application/pdf",
        ),
    ] {
        paths
            .write_blob_atomic(&account_id, &message_id, attachment_id.as_str(), bytes)
            .expect("write source blob");
        let acct = account_id.as_str().to_owned();
        let mid = message_id.as_str().to_owned();
        let att = attachment_id.as_str().to_owned();
        let filename = filename.to_owned();
        let mime_type = mime_type.to_owned();
        let size = bytes.len() as i64;
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_draft_attachment_source", move |conn| {
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id,
                        filename, mime_type, size_bytes, is_inline,
                        blob_uuid, blob_state, imap_section
                     ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, 0, ?7, 'Cached', NULL)",
                    rusqlite::params![att, acct, mid, filename, mime_type, size, att],
                )?;
                Ok(())
            })
            .await
            .expect("seed source attachment");
        drop(guard);
    }

    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("draft");

    let appended = core
        .add_draft_attachments_from_message(&draft_id, &account_id, &message_id)
        .await
        .expect("append attachments");
    assert_eq!(appended.len(), 2);
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert_eq!(loaded.attachments.len(), 2);
    assert!(loaded.attachments.iter().all(|att| att.blob_available));
    assert_eq!(
        paths
            .read_draft_blob_verified(&account_id, &draft_id, &loaded.attachments[0].attachment_id)
            .expect("read draft blob")
            .expect("draft blob"),
        b"first-bytes"
    );

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn add_draft_attachments_from_message_sweeps_prepared_blobs_on_offline_failure() {
    let (root, paths, core) = boot("draft-add-from-message-offline").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    // Cached first, then RemoteOnly without remote coordinates so the second fetch fails.
    let (_thread_id, message_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Mixed source",
        None,
        "[]",
        "[]",
        true,
        false,
    )
    .await;

    let cached_id = AttachmentId::new_v7();
    paths
        .write_blob_atomic(&account_id, &message_id, cached_id.as_str(), b"cached")
        .expect("write cached blob");
    let offline_id = AttachmentId::new_v7();
    {
        let acct = account_id.as_str().to_owned();
        let mid = message_id.as_str().to_owned();
        let cached = cached_id.as_str().to_owned();
        let offline = offline_id.as_str().to_owned();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_mixed_attachment_sources", move |conn| {
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id,
                        filename, mime_type, size_bytes, is_inline,
                        blob_uuid, blob_state, imap_section
                     ) VALUES (?1, ?2, ?3, NULL, 'cached.txt', 'text/plain', 6, 0, ?4, 'Cached', NULL)",
                    rusqlite::params![cached, acct, mid, cached],
                )?;
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id,
                        filename, mime_type, size_bytes, is_inline,
                        blob_uuid, blob_state, imap_section
                     ) VALUES (?1, ?2, ?3, NULL, 'offline.bin', 'application/octet-stream', 9, 0, NULL, 'RemoteOnly', '2')",
                    rusqlite::params![offline, acct, mid],
                )?;
                Ok(())
            })
            .await
            .expect("seed mixed attachments");
    }

    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("draft");

    let err = core
        .add_draft_attachments_from_message(&draft_id, &account_id, &message_id)
        .await
        .expect_err("offline attachment must fail");
    assert_eq!(err, CoreError::AttachmentUnavailableOffline);
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert!(loaded.attachments.is_empty());
    assert!(!paths.draft_blob_exists(&account_id, &draft_id, &cached_id));
    assert!(!paths.draft_blob_exists(&account_id, &draft_id, &offline_id));

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn boot_gc_keeps_referenced_draft_attachment_blob() {
    let (root, paths, core) = boot("draft-gc-bridge").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("draft");
    let attachment = attach_file(&core, &root, &draft_id, "keep.txt", b"keep-bytes").await;
    let blob_path = paths.draft_blob_path(&account_id, &draft_id, &attachment.attachment_id);
    assert!(blob_path.exists());
    core.shutdown().await.expect("shutdown");

    let second = boot_at(paths.clone()).await;
    assert!(
        blob_path.exists(),
        "startup GC must keep referenced draft blobs"
    );
    let loaded = second
        .load_draft(&draft_id)
        .await
        .expect("load draft")
        .expect("draft");
    assert_eq!(loaded.attachments.len(), 1);
    assert!(loaded.attachments[0].blob_available);
    second.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn boot_gc_skips_sweep_when_draft_attachments_json_is_corrupt() {
    let (root, paths, core) = boot("draft-gc-corrupt").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let draft_id = DraftId::new_v7();
    core.create_draft(
        draft_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Compose,
    )
    .await
    .expect("draft");
    let attachment = attach_file(&core, &root, &draft_id, "corrupt.txt", b"corrupt-bytes").await;
    let blob_path = paths.draft_blob_path(&account_id, &draft_id, &attachment.attachment_id);
    assert!(blob_path.exists());
    core.shutdown().await.expect("shutdown");

    {
        let conn = rusqlite::Connection::open(paths.db_path()).expect("open db");
        conn.execute(
            "UPDATE local_drafts SET attachments_json = 'not-json' WHERE draft_id = ?1",
            rusqlite::params![draft_id.as_str()],
        )
        .expect("corrupt attachments_json");
    }

    let second = boot_at(paths.clone()).await;
    assert!(
        blob_path.exists(),
        "corrupt attachments_json must skip draft blob GC"
    );
    second.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reply_reply_all_forward_save_list_and_discard_follow_the_draft_contract() {
    let (root, paths, core) = boot("reply-flow").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let own_address = account.sender_identities[0].email_address.clone();
    let to_json = format!("[\"{own_address}\", \"team@example.com\"]");
    let (thread_id, message_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Reply",
        Some("first@example.com, second@example.com"),
        &to_json,
        "[\"boss@example.com\"]",
        false,
        true,
    )
    .await;

    let reply_id = DraftId::new_v7();
    let reply = core
        .create_draft(
            reply_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: Some(message_id.clone()),
            },
        )
        .await
        .expect("reply draft");
    assert_eq!(reply.to_addrs, vec!["first@example.com"]);
    assert_eq!(reply.subject, "Re: Reply subject");
    assert_eq!(reply.in_reply_to.as_deref(), Some("source@example.com"));
    assert_eq!(
        reply.references_header.as_deref(),
        Some("root@example.com source@example.com")
    );
    assert_eq!(
        reply.sender_identity_id.as_ref(),
        Some(&account.sender_identities[0].identity_id)
    );

    let reply_all_id = DraftId::new_v7();
    let reply_all = core
        .create_draft(
            reply_all_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::ReplyAll {
                thread_id: thread_id.clone(),
                source_message_id: Some(message_id.clone()),
            },
        )
        .await
        .expect("reply-all draft");
    assert_eq!(
        reply_all.to_addrs,
        vec![
            "first@example.com",
            "second@example.com",
            "team@example.com"
        ]
    );
    assert_eq!(reply_all.cc_addrs, vec!["boss@example.com"]);
    assert!(
        !reply_all
            .to_addrs
            .iter()
            .chain(reply_all.cc_addrs.iter())
            .any(|addr| addr.eq_ignore_ascii_case(&own_address))
    );

    let saved = core
        .save_draft(SaveDraftRequest {
            draft_id: reply_all_id.clone(),
            account_id: account_id.clone(),
            sender_identity_id: Some(account.sender_identities[0].identity_id.clone()),
            to_addrs: vec![String::from("changed@example.com")],
            cc_addrs: Vec::new(),
            bcc_addrs: vec![String::from("secret@example.com")],
            subject: String::from("Changed subject"),
            body_text: String::from("Changed body"),
        })
        .await
        .expect("save draft");
    assert_eq!(saved.subject, "Changed subject");
    assert_eq!(saved.body_text, "Changed body");
    assert_eq!(saved.to_addrs, vec!["changed@example.com"]);
    assert_eq!(saved.bcc_addrs, vec!["secret@example.com"]);

    let forward_id = DraftId::new_v7();
    let forward = core
        .create_draft(
            forward_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id: thread_id.clone(),
                source_message_id: Some(message_id.clone()),
            },
        )
        .await
        .expect("forward draft");
    assert_eq!(forward.subject, "Fwd: Reply subject");
    assert!(forward.body_text.starts_with("Forwarded message\n"));
    assert!(
        forward
            .body_text
            .contains("From: Alice <alice@example.com>")
    );
    assert!(forward.body_text.contains("Source plain body."));

    let mailto_id = DraftId::new_v7();
    let mailto = core
        .create_draft(
            mailto_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Mailto {
                to_addrs: vec![String::from("to@example.com")],
                cc_addrs: vec![String::from("cc@example.com")],
                bcc_addrs: vec![String::from("bcc@example.com")],
                subject: String::from("Mailto subject"),
                body_text: String::from("Mailto body"),
            },
        )
        .await
        .expect("mailto draft");
    assert_eq!(mailto.to_addrs, vec!["to@example.com"]);
    assert_eq!(mailto.cc_addrs, vec!["cc@example.com"]);
    assert_eq!(mailto.bcc_addrs, vec!["bcc@example.com"]);
    assert_eq!(mailto.subject, "Mailto subject");
    assert_eq!(mailto.body_text, "Mailto body");

    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account_id.clone()),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list drafts");
    assert_eq!(page.total_count, 4);

    for id in [&reply_id, &reply_all_id, &forward_id, &mailto_id] {
        core.discard_draft(id).await.expect("discard");
    }
    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account_id.clone()),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list drafts after discard");
    assert_eq!(page.total_count, 0);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
    let _ = paths;
}

#[tokio::test]
async fn reply_skips_newer_sent_message_and_forward_uses_latest_source() {
    let (root, _paths, core) = boot("reply-sent-selection").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let own_address = account.sender_identities[0].email_address.clone();
    let to_json = format!("[\"{own_address}\", \"team@example.com\"]");
    let (thread_id, _source_message_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Reply",
        Some("first@example.com, second@example.com"),
        &to_json,
        "[\"boss@example.com\"]",
        false,
        true,
    )
    .await;

    let sent_message_id = MessageId::new_v7();
    let acct = account_id.as_str().to_owned();
    let tid = thread_id.as_str().to_owned();
    let mid = sent_message_id.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_newer_sent", move |conn| {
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
                    NULL, NULL, NULL,
                    'sent-newer@example.com', NULL, '[]',
                    'Me', 'me@example.com', '[\"sent-target@example.com\"]', '[]',
                    NULL, NULL, 'Sent newer subject', 'Sent newer snippet',
                    '2026-12-01T00:00:02Z', 2000, 256,
                    0, 0, 0, 'Cached',
                    2000, 2000
                 )",
                rusqlite::params![mid, acct, tid],
            )?;
            conn.execute(
                "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                 VALUES (?1, NULL, 'Sent newer body.', 2000)",
                rusqlite::params![mid],
            )?;
            Ok(())
        })
        .await
        .expect("seed newer sent");
    drop(guard);

    let reply_id = DraftId::new_v7();
    let reply = core
        .create_draft(
            reply_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: None,
            },
        )
        .await
        .expect("reply draft");
    let loaded_reply = core
        .load_draft(&reply_id)
        .await
        .expect("load reply")
        .expect("reply");
    assert_eq!(loaded_reply.to_addrs, vec!["first@example.com"]);
    assert_eq!(
        loaded_reply.in_reply_to.as_deref(),
        Some("source@example.com")
    );
    assert_eq!(
        loaded_reply.references_header.as_deref(),
        Some("root@example.com source@example.com")
    );
    assert_eq!(loaded_reply.subject, "Re: Reply subject");
    assert_eq!(reply.in_reply_to, loaded_reply.in_reply_to);

    let reply_all_id = DraftId::new_v7();
    core.create_draft(
        reply_all_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::ReplyAll {
            thread_id: thread_id.clone(),
            source_message_id: None,
        },
    )
    .await
    .expect("reply all draft");
    let loaded_reply_all = core
        .load_draft(&reply_all_id)
        .await
        .expect("load reply all")
        .expect("reply all");
    assert_eq!(
        loaded_reply_all.to_addrs,
        vec![
            "first@example.com",
            "second@example.com",
            "team@example.com"
        ]
    );
    assert_eq!(loaded_reply_all.cc_addrs, vec!["boss@example.com"]);
    assert!(
        !loaded_reply_all
            .to_addrs
            .iter()
            .chain(loaded_reply_all.cc_addrs.iter())
            .any(|addr| addr == "sent-target@example.com")
    );

    let forward_id = DraftId::new_v7();
    core.create_draft(
        forward_id.clone(),
        Some(account_id.clone()),
        DraftPrefill::Forward {
            thread_id: thread_id.clone(),
            source_message_id: None,
        },
    )
    .await
    .expect("forward draft");
    let loaded_forward = core
        .load_draft(&forward_id)
        .await
        .expect("load forward")
        .expect("forward");
    assert_eq!(loaded_forward.subject, "Fwd: Sent newer subject");
    assert!(loaded_forward.to_addrs.is_empty());
    assert!(loaded_forward.cc_addrs.is_empty());
    assert!(loaded_forward.in_reply_to.is_none());
    assert!(loaded_forward.references_header.is_none());
    assert!(loaded_forward.body_text.contains("Sent newer body."));

    for id in [&reply_id, &reply_all_id, &forward_id] {
        core.discard_draft(id).await.expect("discard");
    }
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn forward_draft_reload_reports_missing_draft_blob() {
    let (root, paths, core) = boot("forward-missing-draft-blob").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let (thread_id, message_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Missing blob",
        None,
        "[]",
        "[]",
        true,
        true,
    )
    .await;

    let source_attachment_id = AttachmentId::new_v7();
    let blob_uuid = source_attachment_id.as_str().to_owned();
    paths
        .write_blob_atomic(&account_id, &message_id, &blob_uuid, b"cached-bytes")
        .expect("write source blob");
    let acct = account_id.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    let att = source_attachment_id.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_cached_source", move |conn| {
            conn.execute(
                "INSERT INTO attachments (
                    attachment_id, account_id, message_id, content_id,
                    filename, mime_type, size_bytes, is_inline,
                    blob_uuid, blob_state, imap_section
                 ) VALUES (?1, ?2, ?3, NULL, 'report.pdf', 'application/pdf', 12, 0,
                           ?4, 'Cached', NULL)",
                rusqlite::params![att, acct, mid, blob_uuid],
            )?;
            Ok(())
        })
        .await
        .expect("seed source attachment");
    drop(guard);

    let draft_id = DraftId::new_v7();
    let draft = core
        .create_draft(
            draft_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id,
                source_message_id: Some(message_id),
            },
        )
        .await
        .expect("forward draft");
    assert_eq!(draft.attachments.len(), 1);
    let attachment = draft.attachments[0].clone();
    assert!(attachment.blob_available);
    let draft_blob_path = paths.draft_blob_path(&account_id, &draft_id, &attachment.attachment_id);
    assert!(draft_blob_path.exists());
    std::fs::remove_file(&draft_blob_path).expect("delete draft blob");

    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load draft")
        .expect("draft row");
    assert_eq!(loaded.attachments.len(), 1);
    assert_eq!(
        loaded.attachments[0].attachment_id,
        attachment.attachment_id
    );
    assert!(!loaded.attachments[0].blob_available);

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn forward_copies_cached_attachments_and_fails_cleanly_when_remote_only_is_offline() {
    let (root, paths, core) = boot("forward-attachments").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let (thread_id, message_id) =
        seed_thread_with_message(&core, &account_id, "Cached", None, "[]", "[]", true, true).await;

    let cached_attachment_id = AttachmentId::new_v7();
    let blob_uuid = cached_attachment_id.as_str().to_owned();
    paths
        .write_blob_atomic(&account_id, &message_id, &blob_uuid, b"cached-bytes")
        .expect("write cached blob");
    let acct = account_id.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    let att = cached_attachment_id.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_cached_attachment", move |conn| {
            conn.execute(
                "INSERT INTO attachments (
                    attachment_id, account_id, message_id, content_id,
                    filename, mime_type, size_bytes, is_inline,
                    blob_uuid, blob_state, imap_section
                 ) VALUES (?1, ?2, ?3, NULL, 'report.pdf', 'application/pdf', 12, 0,
                           ?4, 'Cached', NULL)",
                rusqlite::params![att, acct, mid, blob_uuid],
            )?;
            Ok(())
        })
        .await
        .expect("seed attachment");
    drop(guard);

    let draft_id = DraftId::new_v7();
    let draft = core
        .create_draft(
            draft_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id,
                source_message_id: Some(message_id),
            },
        )
        .await
        .expect("forward cached attachment");
    assert_eq!(draft.attachments.len(), 1);
    assert!(draft.attachments[0].blob_available);
    assert!(draft.attachments[0].filename.ends_with(".pdf"));
    let loaded = core
        .load_draft(&draft_id)
        .await
        .expect("load")
        .expect("draft");
    assert!(loaded.attachments[0].blob_available);
    assert!(paths.draft_blob_exists(&account_id, &draft_id, &draft.attachments[0].attachment_id));
    core.remove_draft_attachment(&draft_id, &draft.attachments[0].attachment_id)
        .await
        .expect("remove draft attachment");
    assert!(!paths.draft_blob_exists(&account_id, &draft_id, &draft.attachments[0].attachment_id));

    // A separate thread whose only attachment is RemoteOnly without remote coordinates.
    let (offline_thread, offline_message) =
        seed_thread_with_message(&core, &account_id, "Offline", None, "[]", "[]", true, false)
            .await;
    let offline_att = AttachmentId::new_v7();
    let acct = account_id.as_str().to_owned();
    let mid = offline_message.as_str().to_owned();
    let att = offline_att.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_remote_attachment", move |conn| {
            conn.execute(
                "INSERT INTO attachments (
                    attachment_id, account_id, message_id, content_id,
                    filename, mime_type, size_bytes, is_inline,
                    blob_uuid, blob_state, imap_section
                 ) VALUES (?1, ?2, ?3, NULL, 'remote.bin', 'application/octet-stream', 99, 0,
                           NULL, 'RemoteOnly', '2')",
                rusqlite::params![att, acct, mid],
            )?;
            Ok(())
        })
        .await
        .expect("seed remote attachment");
    drop(guard);

    let failed_id = DraftId::new_v7();
    let err = core
        .create_draft(
            failed_id.clone(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id: offline_thread,
                source_message_id: Some(offline_message),
            },
        )
        .await
        .expect_err("offline attachment must fail");
    assert_eq!(err, CoreError::AttachmentUnavailableOffline);
    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account_id.clone()),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list");
    assert_eq!(
        page.total_count, 1,
        "failed forward must leave no draft row"
    );
    assert!(
        !paths.draft_blob_dir(&account_id, &failed_id).exists(),
        "failed forward must sweep its draft blobs"
    );

    core.discard_draft(&draft_id).await.expect("discard");
    assert!(!paths.draft_blob_dir(&account_id, &draft_id).exists());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_seeds_reply_headers_stays_isolated_and_promotes() {
    let (root, _paths, core) = boot("quick-reply-service").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let default_identity = account
        .sender_identities
        .iter()
        .find(|identity| identity.is_default)
        .expect("default identity")
        .identity_id
        .clone();
    let (thread_id, source_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Quick source",
        None,
        "[\"hello@m41domain.example\"]",
        "[]",
        false,
        false,
    )
    .await;

    // A newer Sent message must not become the QuickReply source.
    let newer_sent_id = MessageId::new_v7();
    let acct = account_id.as_str().to_owned();
    let tid = thread_id.as_str().to_owned();
    let mid = newer_sent_id.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_newer_sent_for_quick_reply", move |conn| {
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
                    'Sent', 1, 8,
                    'newer-sent@example.com', NULL, '[]',
                    'Me', 'hello@m41domain.example', '[]', '[]',
                    NULL, NULL, 'Newer sent subject', '',
                    '2026-12-02T00:00:00Z', 2000, 64,
                    0, 0, 0, 'Cached',
                    2000, 2000
                 )",
                rusqlite::params![&mid, &acct, &tid],
            )?;
            conn.execute(
                "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                 VALUES (?1, NULL, 'Newer sent body.', 2000)",
                rusqlite::params![mid],
            )?;
            Ok(())
        })
        .await
        .expect("seed newer Sent message");
    drop(guard);

    let created = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply");
    assert_eq!(created.draft_kind, DraftKind::QuickReply);
    assert_eq!(created.thread_id, Some(thread_id.clone()));
    assert_eq!(created.sender_identity_id, Some(default_identity));
    assert_eq!(created.to_addrs, vec!["alice@example.com"]);
    assert_eq!(created.subject, "Re: Quick source subject");
    assert_eq!(created.in_reply_to.as_deref(), Some("source@example.com"));
    assert_ne!(
        created.in_reply_to.as_deref(),
        Some("newer-sent@example.com"),
        "a newer Sent message must not seed the QuickReply"
    );
    assert!(
        created
            .references_header
            .as_deref()
            .is_some_and(|refs| refs.contains("root@example.com")),
        "reply references must carry the thread root"
    );
    assert!(created.body_text.is_empty());

    let again = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("idempotent quick reply");
    assert_eq!(again.draft_id, created.draft_id);

    let composer = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: Some(source_id),
            },
        )
        .await
        .expect("composer reply draft");
    assert_eq!(composer.draft_kind, DraftKind::Composer);
    assert_ne!(composer.draft_id, created.draft_id);

    let saved = core
        .save_draft(SaveDraftRequest {
            draft_id: created.draft_id.clone(),
            account_id: account_id.clone(),
            sender_identity_id: created.sender_identity_id.clone(),
            to_addrs: created.to_addrs.clone(),
            cc_addrs: created.cc_addrs.clone(),
            bcc_addrs: created.bcc_addrs.clone(),
            subject: created.subject.clone(),
            body_text: String::from("Quick body"),
        })
        .await
        .expect("save quick reply");
    assert_eq!(saved.body_text, "Quick body");
    let composer_after = core
        .load_draft(&composer.draft_id)
        .await
        .expect("load composer")
        .expect("composer survives");
    assert!(composer_after.body_text.is_empty());
    assert_eq!(composer_after.draft_kind, DraftKind::Composer);

    let promoted = core
        .promote_quick_reply_to_composer(&created.draft_id)
        .await
        .expect("promote quick reply");
    assert_eq!(promoted.draft_kind, DraftKind::Composer);
    assert_eq!(promoted.thread_id, Some(thread_id));
    assert_eq!(promoted.body_text, "Quick body");
    assert_eq!(promoted.to_addrs, created.to_addrs);
    assert_eq!(promoted.cc_addrs, created.cc_addrs);
    assert_eq!(promoted.subject, created.subject);
    assert_eq!(promoted.in_reply_to, created.in_reply_to);
    assert_eq!(promoted.references_header, created.references_header);
    assert_eq!(promoted.sender_identity_id, created.sender_identity_id);

    let promoted_again = core
        .promote_quick_reply_to_composer(&created.draft_id)
        .await
        .expect("promote is idempotent");
    assert_eq!(promoted_again.draft_kind, DraftKind::Composer);
    assert_eq!(promoted_again.draft_id, created.draft_id);

    let composer_promoted = core
        .promote_quick_reply_to_composer(&composer.draft_id)
        .await
        .expect("a Composer draft is returned unchanged");
    assert_eq!(composer_promoted.draft_kind, DraftKind::Composer);
    assert_eq!(composer_promoted.draft_id, composer.draft_id);

    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account_id.clone()),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list drafts");
    assert_eq!(page.total_count, 2);
    assert!(
        page.rows
            .iter()
            .all(|row| row.draft_kind == DraftKind::Composer)
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_requires_a_received_message_and_existing_thread() {
    let (root, _paths, core) = boot("quick-reply-no-source").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let acct = account_id.as_str().to_owned();
    let tid = thread_id.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    let guard = core.store.lock().await;
    guard
        .as_ref()
        .expect("store")
        .write_immediate("seed_sent_only_thread", move |conn| {
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 'Sent only', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                rusqlite::params![&tid, &acct],
            )?;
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
                    NULL, NULL, NULL,
                    'sent@example.com', NULL, '[]',
                    'Me', 'hello@m41domain.example', '[]', '[]',
                    NULL, NULL, 'Sent only', '',
                    '2026-12-01T00:00:00Z', 1000, 32,
                    0, 0, 0, 'Cached',
                    1000, 1000
                 )",
                rusqlite::params![&mid, &acct, &tid],
            )?;
            Ok(())
        })
        .await
        .expect("seed sent thread");
    drop(guard);

    let err = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect_err("Sent-only thread has no reply source");
    assert_eq!(err, CoreError::Validation("No received message"));
    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account_id),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list drafts");
    assert_eq!(page.total_count, 0);

    let missing = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), ThreadId::new_v7())
        .await
        .expect_err("missing thread");
    assert_eq!(missing, CoreError::Validation("Thread not found"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn gmail_duplicate_reply_forward_and_self_sent_seeding_pick_correct_source() {
    let (root, paths, core) = boot("gmail-draft-seeding").await;
    let account = core
        .add_account(valid_icloud_request())
        .await
        .expect("account");
    let account_id = account.account_id.clone();

    // 1. Thread with received message (Inbox + Archive) and newer Sent reply (Sent + Archive mixed-case).
    let (tid_gmail, _) = seed_thread_with_message(
        &core,
        &account_id,
        "Gmail reply",
        None,
        "[\"hello@m41domain.example\"]",
        "[]",
        false,
        true,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &tid_gmail,
        "archive",
        "source@example.com",
        "alice@example.com",
        "Gmail reply subject",
        1000,
        101,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &tid_gmail,
        "sent",
        "my-reply@Gmail.COM",
        "hello@m41domain.example",
        "Re: Gmail reply subject",
        2000,
        102,
    )
    .await;
    // Archive copy of our sent reply is 1ms newer so raw SQL order puts Archive first.
    append_thread_message(
        &core,
        &account_id,
        &tid_gmail,
        "archive",
        "my-reply@gmail.com",
        "hello@m41domain.example",
        "Re: Gmail reply subject",
        2001,
        103,
    )
    .await;

    let qr = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), tid_gmail.clone())
        .await
        .expect("quick reply targets latest external sender");
    assert_eq!(
        qr.to_addrs,
        vec!["alice@example.com"],
        "Quick Reply must skip Gmail Archive copy of our own Sent reply"
    );

    let reply = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            DraftPrefill::Reply {
                thread_id: tid_gmail.clone(),
                source_message_id: None,
            },
        )
        .await
        .expect("implicit Reply targets external sender");
    assert_eq!(reply.to_addrs, vec!["alice@example.com"]);

    // 2. Sent-only Gmail thread (Sent + Archive) must reject Quick Reply.
    let tid_sent_only = ThreadId::new_v7();
    {
        let acct = account_id.as_str().to_owned();
        let tid = tid_sent_only.as_str().to_owned();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_sent_archive_thread", move |conn| {
                conn.execute(
                    "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
                     VALUES (?1, ?2, 'Sent only', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![&tid, &acct],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
    append_thread_message(
        &core,
        &account_id,
        &tid_sent_only,
        "sent",
        "only-sent@Gmail.COM",
        "hello@m41domain.example",
        "Sent only",
        1000,
        201,
    )
    .await;
    append_thread_message(
        &core,
        &account_id,
        &tid_sent_only,
        "archive",
        "only-sent@gmail.com",
        "hello@m41domain.example",
        "Sent only",
        1001,
        202,
    )
    .await;
    let err = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), tid_sent_only)
        .await
        .expect_err("Sent+Archive thread has no received message");
    assert_eq!(err, CoreError::Validation("No received message"));

    // 3. Self-sent email (Inbox + Sent + Archive): Quick Reply succeeds via Inbox, and explicit source_message_id works for both.
    let (tid_self, self_inbox_id) = seed_thread_with_message(
        &core,
        &account_id,
        "Self sent",
        None,
        "[\"hello@m41domain.example\"]",
        "[]",
        false,
        false,
    )
    .await;
    let self_sent_id = MessageId::new_v7();
    {
        let acct = account_id.as_str().to_owned();
        let tid = tid_self.as_str().to_owned();
        let mid_sent = self_sent_id.as_str().to_owned();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_self_sent_copies", move |conn| {
                conn.execute(
                    "UPDATE messages SET from_address = 'hello@m41domain.example', rfc_message_id = 'self-1@example.com' \
                     WHERE thread_id = ?1",
                    rusqlite::params![&tid],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'sent', 'Sent', 2, 1, 'self-1@example.com',
                        'Me', 'hello@m41domain.example', '[\"hello@m41domain.example\"]', '[]',
                        'Self sent subject', '', '2026-12-01T00:00:00Z', 1005, 64,
                        0, 0, 0, 'Cached', 1005, 1005
                     )",
                    rusqlite::params![&mid_sent, &acct, &tid],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
    let self_qr = core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), tid_self.clone())
        .await
        .expect("self-sent Inbox copy allows Quick Reply");
    assert_eq!(self_qr.in_reply_to.as_deref(), Some("self-1@example.com"));
    for explicit_id in [&self_inbox_id, &self_sent_id] {
        let explicit = core
            .create_draft(
                DraftId::new_v7(),
                Some(account_id.clone()),
                DraftPrefill::Forward {
                    thread_id: tid_self.clone(),
                    source_message_id: Some(explicit_id.clone()),
                },
            )
            .await
            .expect("explicit source_message_id works on raw rows");
        assert!(explicit.subject.contains("Self sent subject"));
    }

    // 4. BH-9 / ECH-9: Forward prefers Cached Archive over HeadersOnly Inbox (carrying body + cached attachment),
    //    and implicit Reply skips newer Trash rows before fallback.
    let tid_fwd = ThreadId::new_v7();
    let mid_inbox_hdr = MessageId::new_v7();
    let mid_arch_cached = MessageId::new_v7();
    let blob_uuid = uuid::Uuid::now_v7().to_string();
    paths
        .write_blob_atomic(&account_id, &mid_arch_cached, &blob_uuid, b"PDF-CONTENT")
        .expect("write cached attachment blob");
    {
        let acct = account_id.as_str().to_owned();
        let tid = tid_fwd.as_str().to_owned();
        let mid_hdr = mid_inbox_hdr.as_str().to_owned();
        let mid_cached = mid_arch_cached.as_str().to_owned();
        let att_id = AttachmentId::new_v7().as_str().to_owned();
        let buuid = blob_uuid.clone();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_forward_cached_over_hdr", move |conn| {
                conn.execute(
                    "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
                     VALUES (?1, ?2, 'Fwd Subject', '', '2026-12-01T00:00:00Z', 3000, 0, 0, 1, 3000, 3000)",
                    rusqlite::params![&tid, &acct],
                )?;
                // Inbox HeadersOnly copy (no body/attachments)
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'inbox', 'INBOX', 1, 1, 'fwd-dup@example.com',
                        'Bob', 'bob@example.com', '[\"hello@m41domain.example\"]', '[]',
                        'Fwd Subject', 'HeadersOnly snippet', '2026-12-01T00:00:00Z', 2000, 64,
                        0, 0, 0, 'HeadersOnly', 2000, 2000
                     )",
                    rusqlite::params![&mid_hdr, &acct, &tid],
                )?;
                // Archive Cached copy with full body + cached PDF attachment
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'archive', '[Gmail]/All Mail', 2, 1, 'fwd-dup@example.com',
                        'Bob', 'bob@example.com', '[\"hello@m41domain.example\"]', '[]',
                        'Fwd Subject', 'Full snippet', '2026-12-01T00:00:00Z', 2000, 256,
                        0, 0, 1, 'Cached', 2000, 2000
                     )",
                    rusqlite::params![&mid_cached, &acct, &tid],
                )?;
                conn.execute(
                    "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                     VALUES (?1, NULL, 'Full cached body text for forwarding.', 2000)",
                    rusqlite::params![&mid_cached],
                )?;
                conn.execute(
                    "INSERT INTO attachments (attachment_id, account_id, message_id, filename, mime_type, \
                        size_bytes, is_inline, blob_uuid, blob_state) \
                     VALUES (?1, ?2, ?3, 'report.pdf', 'application/pdf', 11, 0, ?4, 'Cached')",
                    rusqlite::params![&att_id, &acct, &mid_cached, &buuid],
                )?;
                // Newer Trash message with different rfc_message_id (must be skipped by implicit Reply & Forward)
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'trash', 'Trash', 3, 1, 'trashed@example.com',
                        'Spam', 'spam@example.com', '[\"hello@m41domain.example\"]', '[]',
                        'Fwd Subject', 'Trashed', '2026-12-01T00:01:00Z', 3000, 32,
                        0, 0, 0, 'Cached', 3000, 3000
                     )",
                    rusqlite::params![MessageId::new_v7().as_str(), &acct, &tid],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    let fwd = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id: tid_fwd.clone(),
                source_message_id: None,
            },
        )
        .await
        .expect("implicit Forward picks Cached Archive copy");
    assert!(
        fwd.body_text
            .contains("Full cached body text for forwarding."),
        "Forward must carry body from Cached Archive copy, got: {}",
        fwd.body_text
    );
    assert_eq!(fwd.attachments.len(), 1);
    assert_eq!(fwd.attachments[0].filename, "report.pdf");

    let reply_skip_trash = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            DraftPrefill::Reply {
                thread_id: tid_fwd,
                source_message_id: None,
            },
        )
        .await
        .expect("implicit Reply skips Trash");
    assert_eq!(reply_skip_trash.to_addrs, vec!["bob@example.com"]);

    // 5. Implicit Forward prefers Cached Archive over HeadersOnly Sent (same rfc_message_id),
    //    and implicit Reply on a Sent + newer Trash thread falls back to Sent instead of Trash.
    let tid_sent_fwd = ThreadId::new_v7();
    let mid_sent_hdr = MessageId::new_v7();
    let mid_arch_sent_cached = MessageId::new_v7();
    let blob_sent_uuid = uuid::Uuid::now_v7().to_string();
    paths
        .write_blob_atomic(
            &account_id,
            &mid_arch_sent_cached,
            &blob_sent_uuid,
            b"SENT-PDF",
        )
        .expect("write sent archive attachment blob");
    {
        let acct = account_id.as_str().to_owned();
        let tid = tid_sent_fwd.as_str().to_owned();
        let mid_sh = mid_sent_hdr.as_str().to_owned();
        let mid_ac = mid_arch_sent_cached.as_str().to_owned();
        let att_id = AttachmentId::new_v7().as_str().to_owned();
        let buuid = blob_sent_uuid.clone();
        let guard = core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_sent_hdr_vs_archive_cached_and_trash", move |conn| {
                conn.execute(
                    "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
                     VALUES (?1, ?2, 'Sent Fwd', '', '2026-12-01T00:00:00Z', 5000, 0, 0, 2, 5000, 5000)",
                    rusqlite::params![&tid, &acct],
                )?;
                // Sent copy is HeadersOnly
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'sent', '[Gmail]/Sent Mail', 4, 1, 'sent-fwd@example.com',
                        'Me', 'hello@m41domain.example', '[\"partner@example.com\"]', '[]',
                        'Sent Fwd', 'Sent hdr snippet', '2026-12-01T00:00:00Z', 4000, 64,
                        0, 0, 0, 'HeadersOnly', 4000, 4000
                     )",
                    rusqlite::params![&mid_sh, &acct, &tid],
                )?;
                // Archive copy of the same sent email is Cached with body + attachment
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'archive', '[Gmail]/All Mail', 5, 1, 'sent-fwd@example.com',
                        'Me', 'hello@m41domain.example', '[\"partner@example.com\"]', '[]',
                        'Sent Fwd', 'Cached archive snippet', '2026-12-01T00:00:00Z', 4000, 256,
                        0, 0, 1, 'Cached', 4000, 4000
                     )",
                    rusqlite::params![&mid_ac, &acct, &tid],
                )?;
                conn.execute(
                    "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                     VALUES (?1, NULL, 'Full cached sent body for forwarding.', 4000)",
                    rusqlite::params![&mid_ac],
                )?;
                conn.execute(
                    "INSERT INTO attachments (attachment_id, account_id, message_id, filename, mime_type, \
                        size_bytes, is_inline, blob_uuid, blob_state) \
                     VALUES (?1, ?2, ?3, 'sent-doc.pdf', 'application/pdf', 8, 0, ?4, 'Cached')",
                    rusqlite::params![&att_id, &acct, &mid_ac, &buuid],
                )?;
                // Newer Trash message with different rfc_message_id
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, to_json, cc_json, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'trash', 'Trash', 6, 1, 'newer-trash@example.com',
                        'Spammer', 'spammer@example.com', '[\"hello@m41domain.example\"]', '[]',
                        'Sent Fwd', 'Trashed', '2026-12-01T00:01:00Z', 5000, 32,
                        0, 0, 0, 'Cached', 5000, 5000
                     )",
                    rusqlite::params![MessageId::new_v7().as_str(), &acct, &tid],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    let fwd_sent = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id.clone()),
            DraftPrefill::Forward {
                thread_id: tid_sent_fwd.clone(),
                source_message_id: None,
            },
        )
        .await
        .expect("implicit Forward picks Cached Archive over HeadersOnly Sent");
    assert!(
        fwd_sent
            .body_text
            .contains("Full cached sent body for forwarding."),
        "Forward must prefer Cached Archive over HeadersOnly Sent, got: {}",
        fwd_sent.body_text
    );
    assert_eq!(fwd_sent.attachments.len(), 1);
    assert_eq!(fwd_sent.attachments[0].filename, "sent-doc.pdf");

    let reply_sent_over_trash = core
        .create_draft(
            DraftId::new_v7(),
            Some(account_id),
            DraftPrefill::Reply {
                thread_id: tid_sent_fwd,
                source_message_id: None,
            },
        )
        .await
        .expect("implicit Reply on Sent + newer Trash falls back to Sent");
    assert_eq!(
        reply_sent_over_trash.in_reply_to.as_deref(),
        Some("sent-fwd@example.com"),
        "Reply fallback must prefer Sent over newer Trash"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
