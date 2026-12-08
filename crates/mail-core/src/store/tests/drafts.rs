use jiff::Timestamp;

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, AttachmentId, DraftAttachment, DraftId, DraftKind, DraftListQuery, LocalDraft,
    MailboxScope, ProviderKind, SaveDraftRequest, SenderIdentityId, ThreadId,
};
use crate::error::CoreError;
use crate::store::{NewAccountRecord, SqliteStore};

fn new_draft(account_id: &AccountId, thread_id: Option<ThreadId>) -> LocalDraft {
    let now = Timestamp::now();
    LocalDraft {
        draft_id: DraftId::new_v7(),
        account_id: account_id.clone(),
        thread_id,
        draft_kind: DraftKind::Composer,
        sender_identity_id: None,
        to_addrs: vec![String::from("bob@example.com")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: String::from("Hello"),
        body_text: String::from("Body"),
        in_reply_to: None,
        references_header: None,
        attachments: Vec::new(),
        updated_at: now.to_string(),
        updated_at_ms: now.as_millisecond(),
    }
}

async fn seed_account(store: &SqliteStore, label: &str) -> AccountId {
    let account_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(NewAccountRecord {
            account_id: account_id.clone(),
            default_identity_id: SenderIdentityId::new_v7(),
            display_name: label.to_owned(),
            identity_display_name: label.to_owned(),
            from_email: format!("{label}@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: crate::domain::TlsMode::ImplicitTls,
            imap_username: label.to_owned(),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 465,
            smtp_tls_mode: crate::domain::TlsMode::ImplicitTls,
            smtp_username: label.to_owned(),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: crate::domain::SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert account");
    account_id
}

#[tokio::test]
async fn local_draft_insert_save_list_scope_and_discard_round_trip() {
    let (root, paths) = temp_paths("drafts-crud");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_a = seed_account(&store, "alpha").await;
    let acct_b = seed_account(&store, "beta").await;

    let mut draft_a = new_draft(&acct_a, None);
    draft_a.attachments.push(DraftAttachment {
        attachment_id: AttachmentId::new_v7(),
        filename: String::from("report.pdf"),
        mime_type: String::from("application/pdf"),
        size_bytes: 12,
        blob_path: format!(
            "draft_blobs/{}/{}/{}.bin",
            acct_a.as_str(),
            draft_a.draft_id.as_str(),
            "00000000-0000-7000-8000-000000000001"
        ),
        blob_available: false,
    });
    // The path must recompute from the record's own attachment id, so build it exactly.
    draft_a.attachments[0].attachment_id =
        crate::domain::AttachmentId::parse("00000000-0000-7000-8000-000000000001").unwrap();
    draft_a.attachments[0].blob_path = format!(
        "draft_blobs/{}/{}/00000000-0000-7000-8000-000000000001.bin",
        acct_a.as_str(),
        draft_a.draft_id.as_str()
    );
    let draft_a_id = draft_a.draft_id.clone();
    store.insert_local_draft(draft_a).await.expect("insert a");

    let mut draft_b = new_draft(&acct_b, None);
    let draft_b_id = draft_b.draft_id.clone();
    draft_b.updated_at_ms = draft_b.updated_at_ms.saturating_sub(1_000);
    let draft_b_time = draft_b.updated_at_ms;
    store.insert_local_draft(draft_b).await.expect("insert b");

    let saved = store
        .save_local_draft(SaveDraftRequest {
            draft_id: draft_a_id.clone(),
            account_id: acct_a.clone(),
            sender_identity_id: None,
            to_addrs: vec![String::from("carol@example.com")],
            cc_addrs: vec![String::from("dave@example.com")],
            bcc_addrs: Vec::new(),
            subject: String::from("Updated"),
            body_text: String::from("Updated body"),
        })
        .await
        .expect("save");
    assert_eq!(saved.subject, "Updated");
    assert_eq!(saved.body_text, "Updated body");
    assert_eq!(saved.to_addrs, vec!["carol@example.com"]);
    assert_eq!(saved.attachments.len(), 1);

    let mismatch = store
        .save_local_draft(SaveDraftRequest {
            draft_id: draft_a_id.clone(),
            account_id: acct_b.clone(),
            sender_identity_id: None,
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: String::new(),
            body_text: String::new(),
        })
        .await
        .expect_err("account mismatch");
    assert_eq!(mismatch, CoreError::Validation("Draft account mismatch"));

    let missing_identity = store
        .save_local_draft(SaveDraftRequest {
            draft_id: draft_a_id.clone(),
            account_id: acct_a.clone(),
            sender_identity_id: Some(SenderIdentityId::new_v7()),
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: String::from("must not persist"),
            body_text: String::new(),
        })
        .await
        .expect_err("missing identity");
    assert_eq!(
        missing_identity,
        CoreError::Validation("Sender identity not found")
    );
    let unchanged = store
        .read_pool()
        .read("load_after_missing_identity", {
            let id = draft_a_id.clone();
            move |conn| crate::store::load_local_draft_sync(conn, &id)
        })
        .await
        .expect("load")
        .expect("draft");
    assert_eq!(unchanged.subject, "Updated");

    let page = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::AllMailboxes,
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list all");
    assert_eq!(page.total_count, 2);
    let row_a = page
        .rows
        .iter()
        .find(|row| row.draft_id == draft_a_id)
        .expect("draft a row");
    let row_b = page
        .rows
        .iter()
        .find(|row| row.draft_id == draft_b_id)
        .expect("draft b row");
    assert!(row_a.has_attachments);
    assert_eq!(row_a.account_display_name, "alpha");
    assert!(!row_b.has_attachments);
    assert_eq!(page.rows[0].draft_id, draft_a_id);

    let scoped = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(acct_a.clone()),
            offset: 0,
            limit: 20,
        })
        .await
        .expect("list scoped");
    assert_eq!(scoped.total_count, 1);
    assert_eq!(scoped.rows[0].draft_id, draft_a_id);

    let mut draft_c = new_draft(&acct_a, None);
    let draft_c_id = draft_c.draft_id.clone();
    draft_c.updated_at_ms = saved.updated_at_ms.saturating_add(10);
    store.insert_local_draft(draft_c).await.expect("insert c");
    let mut draft_d = new_draft(&acct_b, None);
    let draft_d_id = draft_d.draft_id.clone();
    draft_d.updated_at_ms = draft_b_time.saturating_sub(10);
    store.insert_local_draft(draft_d).await.expect("insert d");

    let paged = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::AllMailboxes,
            offset: 2,
            limit: 2,
        })
        .await
        .expect("paged drafts");
    assert_eq!(paged.total_count, 4);
    assert_eq!(paged.offset, 2);
    assert_eq!(paged.rows.len(), 2);
    assert_eq!(paged.rows[0].draft_id, draft_b_id);
    assert_eq!(paged.rows[1].draft_id, draft_d_id);

    let clamped = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::AllMailboxes,
            offset: 999,
            limit: 2,
        })
        .await
        .expect("clamped drafts");
    assert_eq!(clamped.total_count, 4);
    assert_eq!(clamped.offset, 2);
    assert_eq!(clamped.rows.len(), 2);
    assert_eq!(clamped.rows[0].draft_id, draft_b_id);
    assert_eq!(clamped.rows[1].draft_id, draft_d_id);
    let _ = draft_c_id;

    let all_counts = store
        .read_pool()
        .read("draft_counts", |conn| {
            crate::store::query_folder_counts_sync(conn, &MailboxScope::AllMailboxes)
        })
        .await
        .expect("all counts");
    assert_eq!(all_counts.drafts, 4);
    let scoped_acct = acct_a.clone();
    let scoped_counts = store
        .read_pool()
        .read("draft_counts_scoped", move |conn| {
            crate::store::query_folder_counts_sync(conn, &MailboxScope::Account(scoped_acct))
        })
        .await
        .expect("scoped counts");
    assert_eq!(scoped_counts.drafts, 2);

    let deleted = store.delete_local_draft(&draft_a_id).await.expect("delete");
    assert_eq!(deleted, Some(acct_a));
    assert!(
        store
            .delete_local_draft(&draft_a_id)
            .await
            .expect("idempotent delete")
            .is_none()
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn local_draft_thread_detach_and_attachment_record_updates_work() {
    let (root, paths) = temp_paths("drafts-thread-fk");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct = AccountId::new_v7();
    let thread = ThreadId::new_v7();
    let acct_str = acct.as_str().to_owned();
    let thread_str = thread.as_str().to_owned();
    store
        .write_immediate("seed_thread", move |conn| {
            insert_test_account(conn, &acct_str)?;
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 'T', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 0, 1000, 1000)",
                rusqlite::params![thread_str, acct_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed thread");

    let draft = new_draft(&acct, Some(thread.clone()));
    let draft_id = draft.draft_id.clone();
    store
        .insert_local_draft(draft.clone())
        .await
        .expect("insert");

    let attachment = DraftAttachment {
        attachment_id: AttachmentId::new_v7(),
        filename: String::from("note.txt"),
        mime_type: String::from("text/plain"),
        size_bytes: 4,
        blob_path: String::new(),
        blob_available: false,
    };
    let mut attachment = attachment;
    attachment.blob_path = format!(
        "draft_blobs/{}/{}/{}.bin",
        acct.as_str(),
        draft_id.as_str(),
        attachment.attachment_id.as_str()
    );
    let attachment_id = attachment.attachment_id.clone();
    let updated = store
        .append_local_draft_attachment(&draft_id, &acct, attachment)
        .await
        .expect("append attachment");
    assert_eq!(updated.attachments.len(), 1);

    let updated = store
        .remove_local_draft_attachment(&draft_id, &acct, &attachment_id)
        .await
        .expect("remove attachment");
    assert!(updated.attachments.is_empty());

    let acct_for_delete = acct.clone();
    store
        .write_immediate("delete_thread", move |conn| {
            conn.execute(
                "DELETE FROM threads WHERE account_id = ?1",
                rusqlite::params![acct_for_delete.as_str()],
            )
        })
        .await
        .expect("delete thread");
    let loaded = store
        .read_pool()
        .read("load_draft", move |conn| {
            crate::store::load_local_draft_sync(conn, &draft_id)
        })
        .await
        .expect("load draft")
        .expect("draft survives thread delete");
    assert!(loaded.thread_id.is_none());

    // Account delete cascades the draft row.
    let acct_for_delete = acct.clone();
    store
        .write_immediate("delete_account", move |conn| {
            conn.execute(
                "DELETE FROM accounts WHERE account_id = ?1",
                rusqlite::params![acct_for_delete.as_str()],
            )
        })
        .await
        .expect("delete account");
    let count: i64 = store
        .read_pool()
        .read("count_drafts", |conn| {
            conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| row.get(0))
        })
        .await
        .expect("count");
    assert_eq!(count, 0);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_find_or_insert_and_promote_are_idempotent() {
    let (root, paths) = temp_paths("drafts-quick-reply");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct = AccountId::new_v7();
    let thread = ThreadId::new_v7();
    let acct_str = acct.as_str().to_owned();
    let thread_str = thread.as_str().to_owned();
    store
        .write_immediate("seed_quick_reply_thread", move |conn| {
            insert_test_account(conn, &acct_str)?;
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 'T', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 0, 1000, 1000)",
                rusqlite::params![thread_str, acct_str],
            )?;
            Ok(())
        })
        .await
        .expect("seed thread");

    let message_id = crate::domain::MessageId::new_v7();
    let acct_msg = acct.as_str().to_owned();
    let thread_msg = thread.as_str().to_owned();
    let mid = message_id.as_str().to_owned();
    store
        .write_immediate("seed_quick_reply_message", move |conn| {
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
                    'INBOX', 1, 1,
                    'source@example.com', NULL, '[]',
                    'Alice', 'alice@example.com', '[]', '[]',
                    NULL, NULL, 'T', '',
                    '2026-12-01T00:00:00Z', 1000, 64,
                    0, 0, 0, 'Cached',
                    1000, 1000
                 )",
                rusqlite::params![mid, acct_msg, thread_msg],
            )?;
            Ok(())
        })
        .await
        .expect("seed message");

    let mut first = new_draft(&acct, Some(thread.clone()));
    first.draft_kind = DraftKind::QuickReply;
    first.body_text = String::from("first body");
    let first_id = first.draft_id.clone();
    let created = store
        .get_or_create_local_quick_reply_draft(first.clone())
        .await
        .expect("create quick reply");
    assert_eq!(created.draft_id, first_id);
    assert_eq!(created.draft_kind, DraftKind::QuickReply);
    let page = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(acct.clone()),
            offset: 0,
            limit: 10,
        })
        .await
        .expect("list quick reply");
    assert_eq!(
        page.rows[0].thread_folder,
        Some(crate::domain::StandardFolder::Inbox),
        "the Drafts projection must carry the thread's latest folder"
    );

    let mut second = new_draft(&acct, Some(thread.clone()));
    second.draft_kind = DraftKind::QuickReply;
    second.body_text = String::from("second body");
    let second_id = second.draft_id.clone();
    let existing = store
        .get_or_create_local_quick_reply_draft(second)
        .await
        .expect("return existing quick reply");
    assert_eq!(existing.draft_id, first_id);
    assert_eq!(existing.body_text, "first body");
    assert_ne!(existing.draft_id, second_id);
    let count: i64 = store
        .read_pool()
        .read("count_quick_replies", |conn| {
            conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| row.get(0))
        })
        .await
        .expect("count");
    assert_eq!(count, 1, "only one QuickReply row may exist per thread");

    let promoted = store
        .promote_quick_reply_to_composer(&first_id)
        .await
        .expect("promote");
    assert_eq!(promoted.draft_kind, DraftKind::Composer);
    assert_eq!(promoted.thread_id, Some(thread));
    assert_eq!(promoted.body_text, "first body");
    assert_eq!(promoted.subject, "Hello");
    assert_eq!(promoted.to_addrs, vec!["bob@example.com"]);

    let again = store
        .promote_quick_reply_to_composer(&first_id)
        .await
        .expect("already composer");
    assert_eq!(again.draft_kind, DraftKind::Composer);
    assert_eq!(again.draft_id, first_id);

    let composer = new_draft(&acct, None);
    let composer_id = composer.draft_id.clone();
    store
        .insert_local_draft(composer)
        .await
        .expect("insert composer");
    let unchanged = store
        .promote_quick_reply_to_composer(&composer_id)
        .await
        .expect("promote composer");
    assert_eq!(unchanged.draft_kind, DraftKind::Composer);
    assert_eq!(unchanged.draft_id, composer_id);

    let missing = store
        .promote_quick_reply_to_composer(&DraftId::new_v7())
        .await
        .expect_err("missing draft");
    assert_eq!(missing, CoreError::Validation("Draft not found"));

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn draft_list_thread_folder_prioritizes_non_disposal_and_inbox_over_sent_over_archive() {
    let (root, paths) = temp_paths("drafts-thread-folder-tiebreak");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct = AccountId::new_v7();
    let t_inbox_vs_sent = ThreadId::new_v7();
    let t_sent_vs_archive = ThreadId::new_v7();
    let t_inbox_vs_newer_trash = ThreadId::new_v7();
    let t_trash_only = ThreadId::new_v7();

    let acct_s = acct.as_str().to_owned();
    let tids = (
        t_inbox_vs_sent.as_str().to_owned(),
        t_sent_vs_archive.as_str().to_owned(),
        t_inbox_vs_newer_trash.as_str().to_owned(),
        t_trash_only.as_str().to_owned(),
    );

    store
        .write_immediate("seed_draft_folder_tiebreaks", move |conn| {
            insert_test_account(conn, &acct_s)?;
            for tid in [&tids.0, &tids.1, &tids.2, &tids.3] {
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                        is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'T', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![tid, acct_s],
                )?;
            }
            let mut ins = conn.prepare(
                "INSERT INTO messages (
                    message_id, account_id, thread_id, standard_folder,
                    from_name, from_address, subject, snippet,
                    received_at, received_at_ms, size_bytes,
                    is_unread, is_starred, has_attachments, body_state,
                    created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, 'A', 'a@example.test', 'T', '',
                    '2026-12-01T00:00:00Z', ?5, 32, 0, 0, 0, 'Cached', ?5, ?5
                 )",
            )?;

            // VG-7: inbox vs sent at tied ts; give sent a larger message_id so only folder rank picks inbox.
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000001", acct_s, tids.0, "inbox", 2000_i64
            ])?;
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000099", acct_s, tids.0, "sent", 2000_i64
            ])?;

            // sent vs archive at tied ts; archive has larger message_id -> sent wins.
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000002", acct_s, tids.1, "sent", 2000_i64
            ])?;
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000098", acct_s, tids.1, "archive", 2000_i64
            ])?;

            // BH-10: older inbox beats newer trash (non-disposal ahead of trash/junk).
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000003", acct_s, tids.2, "inbox", 1000_i64
            ])?;
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000097", acct_s, tids.2, "trash", 9000_i64
            ])?;

            // Disposal-only thread still resolves to Trash.
            ins.execute(rusqlite::params![
                "01900000-0000-7000-8000-000000000004", acct_s, tids.3, "trash", 3000_i64
            ])?;
            Ok(())
        })
        .await
        .expect("seed");

    for (tid, updated_ms) in [
        (t_inbox_vs_sent.clone(), 4000),
        (t_sent_vs_archive.clone(), 3000),
        (t_inbox_vs_newer_trash.clone(), 2000),
        (t_trash_only.clone(), 1000),
    ] {
        let mut d = new_draft(&acct, Some(tid));
        d.updated_at_ms = updated_ms;
        store.insert_local_draft(d).await.expect("insert draft");
    }

    let page = store
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(acct),
            offset: 0,
            limit: 10,
        })
        .await
        .expect("list drafts");
    assert_eq!(page.rows.len(), 4);
    assert_eq!(
        page.rows[0].thread_folder,
        Some(crate::domain::StandardFolder::Inbox),
        "inbox beats sent at tied timestamp"
    );
    assert_eq!(
        page.rows[1].thread_folder,
        Some(crate::domain::StandardFolder::Sent),
        "sent beats archive at tied timestamp"
    );
    assert_eq!(
        page.rows[2].thread_folder,
        Some(crate::domain::StandardFolder::Inbox),
        "non-disposal inbox beats newer trash"
    );
    assert_eq!(
        page.rows[3].thread_folder,
        Some(crate::domain::StandardFolder::Trash),
        "trash-only thread resolves to trash"
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
