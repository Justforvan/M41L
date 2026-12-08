//! Store tests for `load_thread_detail_sync`, chronological inline `Sent` + disposal exclusion,
//! HTML-only plain-text fallback, and atomic `persist_fetched_body` FTS5 upgrade (`<= 256 KB`).

use jiff::Timestamp;
use rusqlite::params;

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, MailboxScope, MessageBodyState, MessageId, StandardFolder, ThreadId, ThreadListQuery,
};
use crate::error::CoreError;
use crate::store::{SqliteStore, load_thread_detail_sync, query_thread_list_page_sync};
use crate::sync::ingest::{
    BodyState, MAX_CACHED_MESSAGE_BYTES, RawImapMessage, parse_imap_message_for_on_demand_body,
};

#[tokio::test]
async fn load_thread_detail_chronological_inline_sent_and_disposal_exclusion() {
    let (root, paths) = temp_paths("thread-detail-order");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();

    let m_inbox_1 = MessageId::new_v7();
    let m_sent_2 = MessageId::new_v7();
    let m_trash_3 = MessageId::new_v7();
    let m_junk_4 = MessageId::new_v7();
    let m_inbox_5 = MessageId::new_v7();

    {
        let acct = acct_id.clone();
        let tid_c = tid.clone();
        let ids = (
            m_inbox_1.clone(),
            m_sent_2.clone(),
            m_trash_3.clone(),
            m_junk_4.clone(),
            m_inbox_5.clone(),
        );
        store
            .write_immediate("seed_thread_detail", move |conn| {
                insert_test_account(conn, acct.as_str())?;
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'Quarterly plan', 'Latest', '2026-12-01T14:00:00Z',
                               5000, 1, 0, 5, 1000, 5000)",
                    params![tid_c.as_str(), acct.as_str()],
                )?;

                let rows = [
                    (
                        ids.0.as_str(),
                        "inbox",
                        "Alice",
                        "alice@example.test",
                        1000_i64,
                        0_i64,
                        "First inbox",
                    ),
                    (
                        ids.1.as_str(),
                        "sent",
                        "Me",
                        "me@example.test",
                        2000_i64,
                        0_i64,
                        "Inline sent reply",
                    ),
                    (
                        ids.2.as_str(),
                        "trash",
                        "Bob",
                        "bob@example.test",
                        3000_i64,
                        0_i64,
                        "Trashed msg",
                    ),
                    (
                        ids.3.as_str(),
                        "junk",
                        "Spam",
                        "spam@example.test",
                        4000_i64,
                        1_i64,
                        "Junk msg",
                    ),
                    (
                        ids.4.as_str(),
                        "inbox",
                        "Alice",
                        "alice@example.test",
                        5000_i64,
                        1_i64,
                        "Latest inbox",
                    ),
                ];
                for (mid, folder, from_name, from_addr, ts, unread, body) in rows {
                    conn.execute(
                        "INSERT INTO messages (
                            message_id, account_id, thread_id, standard_folder,
                            from_name, from_address, to_json, cc_json,
                            subject, snippet, received_at, received_at_ms,
                            size_bytes, is_unread, is_starred, has_attachments,
                            body_state, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[\"me@example.test\"]', '[]',
                                   'Quarterly plan', ?7, '2026-12-01T10:00:00Z', ?8,
                                   128, ?9, 0, 0, 'Cached', ?8, ?8)",
                        params![
                            mid,
                            acct.as_str(),
                            tid_c.as_str(),
                            folder,
                            from_name,
                            from_addr,
                            body,
                            ts,
                            unread
                        ],
                    )?;
                    conn.execute(
                        "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                         VALUES (?1, NULL, ?2, ?3)",
                        params![mid, body, ts],
                    )?;
                }
                Ok(())
            })
            .await
            .expect("seed");
    }

    // Non-disposal view (Inbox): chronological received + inline Sent, excluding Trash & Junk.
    let tid_inbox = tid.clone();
    let inbox_detail = store
        .read_pool()
        .read("test_load_inbox", move |conn| {
            load_thread_detail_sync(conn, &tid_inbox, StandardFolder::Inbox)
        })
        .await
        .expect("read")
        .expect("thread exists");

    let inbox_ids: Vec<MessageId> = inbox_detail
        .messages
        .iter()
        .map(|m| m.message_id.clone())
        .collect();
    assert_eq!(inbox_ids, vec![m_inbox_1, m_sent_2, m_inbox_5]);
    assert!(inbox_detail.is_unread);
    assert_eq!(
        inbox_detail.messages[1].standard_folder,
        StandardFolder::Sent
    );
    assert_eq!(
        inbox_detail.messages[1].to_addresses,
        vec!["me@example.test"]
    );

    // Disposal view (Trash): only Trash message.
    let tid_trash = tid.clone();
    let trash_detail = store
        .read_pool()
        .read("test_load_trash", move |conn| {
            load_thread_detail_sync(conn, &tid_trash, StandardFolder::Trash)
        })
        .await
        .expect("read")
        .expect("thread exists");
    assert_eq!(
        trash_detail
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect::<Vec<_>>(),
        vec![m_trash_3]
    );
    assert!(!trash_detail.is_unread);

    // Disposal view (Junk): only Junk message.
    let tid_junk = tid.clone();
    let junk_detail = store
        .read_pool()
        .read("test_load_junk", move |conn| {
            load_thread_detail_sync(conn, &tid_junk, StandardFolder::Junk)
        })
        .await
        .expect("read")
        .expect("thread exists");
    assert_eq!(
        junk_detail
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect::<Vec<_>>(),
        vec![m_junk_4]
    );

    // Missing thread returns None.
    let missing = ThreadId::new_v7();
    let missing_res = store
        .read_pool()
        .read("test_missing", move |conn| {
            load_thread_detail_sync(conn, &missing, StandardFolder::Inbox)
        })
        .await
        .expect("read");
    assert!(missing_res.is_none());

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn load_thread_detail_html_only_uses_sanitized_plain_fallback() {
    let (root, paths) = temp_paths("thread-detail-html-fallback");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    {
        let acct = acct_id.clone();
        let tid_c = tid.clone();
        let mid_c = mid.clone();
        store
            .write_immediate("seed_html_only", move |conn| {
                insert_test_account(conn, acct.as_str())?;
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'HTML newsletter', 'Hello', '2026-12-01T10:00:00Z',
                               1000, 0, 0, 1, 1000, 1000)",
                    params![tid_c.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        from_name, from_address, to_json, cc_json,
                        subject, snippet, received_at, received_at_ms,
                        size_bytes, is_unread, is_starred, has_attachments,
                        body_state, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, 'inbox', 'News', 'news@example.test', '[]', '[]',
                               'HTML newsletter', 'Hello', '2026-12-01T10:00:00Z', 1000,
                               128, 0, 0, 0, 'Cached', 1000, 1000)",
                    params![mid_c.as_str(), acct.as_str(), tid_c.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
                     VALUES (?1, '<html><body><p>Hello <b>world</b></p><script>alert(1)</script></body></html>', NULL, 1000)",
                    params![mid_c.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("seed");
    }

    let tid_q = tid.clone();
    let detail = store
        .read_pool()
        .read("load_html_fallback", move |conn| {
            load_thread_detail_sync(conn, &tid_q, StandardFolder::Inbox)
        })
        .await
        .expect("read")
        .expect("exists");

    assert_eq!(detail.messages.len(), 1);
    assert!(detail.messages[0].body_plain.contains("Hello"));
    assert!(detail.messages[0].body_plain.contains("world"));
    assert!(!detail.messages[0].body_plain.contains("alert(1)"));

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn persist_fetched_body_atomically_upgrades_headers_only_and_indexes_fts_capped_at_256kb() {
    let (root, paths) = temp_paths("persist-fetched-body-fts");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    {
        let acct = acct_id.clone();
        let tid_c = tid.clone();
        let mid_c = mid.clone();
        store
            .write_immediate("seed_headers_only", move |conn| {
                insert_test_account(conn, acct.as_str())?;
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'Old archive note', '', '2025-01-01T10:00:00Z',
                               1000, 0, 0, 1, 1000, 1000)",
                    params![tid_c.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid,
                        from_name, from_address, to_json, cc_json,
                        subject, snippet, received_at, received_at_ms,
                        size_bytes, is_unread, is_starred, has_attachments,
                        body_state, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, 'inbox', 'INBOX', 10, 42,
                               'Archive', 'archive@example.test', '[]', '[]',
                               'Old archive note', '', '2025-01-01T10:00:00Z', 1000,
                               128, 0, 0, 0, 'HeadersOnly', 1000, 1000)",
                    params![mid_c.as_str(), acct.as_str(), tid_c.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("seed");
    }

    // Build an old (>90d) message whose body exceeds 256 KB with a unique token near the start
    // and another token past the 256 KB FTS5 cap.
    let mut big_body = String::from("earlytoken_xyz ");
    big_body.push_str(&"a".repeat(270 * 1024));
    big_body.push_str(" tailtoken_beyond_cap");
    let raw_rfc822 = format!(
        "From: Archive <archive@example.test>\r\nSubject: Old archive note\r\nDate: Wed, 01 Jan 2025 10:00:00 +0000\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{big_body}"
    );
    let parsed = parse_imap_message_for_on_demand_body(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 42,
            internal_date_ms: Some(1000),
            size_bytes: raw_rfc822.len() as u64,
            is_unread: false,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: raw_rfc822.into_bytes(),
            header_only: false,
        },
        Timestamp::now().as_millisecond(),
    );

    let fetched = store
        .persist_fetched_body(&acct_id, &mid, parsed)
        .await
        .expect("persist_fetched_body");
    assert_eq!(fetched.body_state, MessageBodyState::Cached);
    assert!(fetched.body_plain.starts_with("earlytoken_xyz"));

    // Verify FTS5 finds the token within 256 KB, and respects the <= 256 KB cap.
    let early_page = store
        .read_pool()
        .read("fts_early", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("earlytoken_xyz")),
                    offset: 0,
                    limit: 20,
                },
            )
        })
        .await
        .expect("fts early");
    assert_eq!(early_page.total_count, 1);

    let tail_page = store
        .read_pool()
        .read("fts_tail", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("tailtoken_beyond_cap")),
                    offset: 0,
                    limit: 20,
                },
            )
        })
        .await
        .expect("fts tail");
    assert_eq!(tail_page.total_count, 0);

    // Reject non-Cached parsed body (e.g. malformed/header-only) before mutating SQLite.
    let non_cached = parse_imap_message_for_on_demand_body(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 42,
            internal_date_ms: Some(1000),
            size_bytes: 0,
            is_unread: false,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: Vec::new(),
            header_only: true,
        },
        Timestamp::now().as_millisecond(),
    );
    assert_eq!(non_cached.body_state, BodyState::HeadersOnly);
    let reject_err = store
        .persist_fetched_body(&acct_id, &mid, non_cached)
        .await
        .expect_err("non-Cached body must be rejected");
    assert_eq!(
        reject_err,
        CoreError::Validation("Message body unavailable")
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn on_demand_body_over_25mb_caches_body_without_inline_attachments() {
    let raw_rfc822 = concat!(
        "From: Archive <archive@example.test>\r\n",
        "Subject: Huge message\r\n",
        "Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"b1\"\r\n",
        "\r\n",
        "--b1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Readable body over cap.\r\n",
        "--b1\r\n",
        "Content-Type: image/png\r\n",
        "Content-ID: <big@example.test>\r\n",
        "Content-Disposition: inline\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--b1\r\n",
        "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"report.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "JVBERi0xLjQK\r\n",
        "--b1--\r\n"
    )
    .as_bytes()
    .to_vec();

    let parsed = parse_imap_message_for_on_demand_body(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 43,
            internal_date_ms: Some(1000),
            size_bytes: MAX_CACHED_MESSAGE_BYTES + 1,
            is_unread: false,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: raw_rfc822,
            header_only: false,
        },
        Timestamp::now().as_millisecond(),
    );

    assert_eq!(parsed.body_state, BodyState::Cached);
    assert!(parsed.has_attachments);
    assert_eq!(parsed.attachments.len(), 1);
    assert!(!parsed.attachments[0].is_inline);
    assert!(parsed.attachments[0].inline_bytes.is_none());
    assert_eq!(parsed.attachments[0].filename, "report.pdf");
    assert!(
        parsed
            .raw_plain
            .as_deref()
            .is_some_and(|s| s.contains("Readable body over cap."))
    );
}

#[tokio::test]
async fn load_inline_cid_attachments_and_verified_blob_read_filters_raster_vs_svg() {
    use crate::store::load_inline_cid_attachments_sync;

    let (root, paths) = temp_paths("inline-cid-blobs");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let svg_bytes =
        b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec();
    let png_blob_uuid = uuid::Uuid::now_v7().to_string();
    let svg_blob_uuid = uuid::Uuid::now_v7().to_string();

    paths
        .write_blob_atomic(&acct_id, &mid, &png_blob_uuid, &png_bytes)
        .expect("write png blob");
    paths
        .write_blob_atomic(&acct_id, &mid, &svg_blob_uuid, &svg_bytes)
        .expect("write svg blob");

    let inline_png_att_id =
        crate::domain::AttachmentId::parse("01930000-0000-7000-8000-000000000001").expect("uuid");
    let inline_svg_att_id =
        crate::domain::AttachmentId::parse("01930000-0000-7000-8000-000000000002").expect("uuid");
    let non_inline_pdf_att_id =
        crate::domain::AttachmentId::parse("01930000-0000-7000-8000-000000000003").expect("uuid");
    let remote_inline_att_id =
        crate::domain::AttachmentId::parse("01930000-0000-7000-8000-000000000004").expect("uuid");

    {
        let acct = acct_id.clone();
        let tid_c = tid.clone();
        let mid_c = mid.clone();
        let png_u = png_blob_uuid.clone();
        let svg_u = svg_blob_uuid.clone();
        let a1 = inline_png_att_id.clone();
        let a2 = inline_svg_att_id.clone();
        let a3 = non_inline_pdf_att_id.clone();
        let a4 = remote_inline_att_id.clone();
        store
            .write_immediate("seed_inline_cids", move |conn| {
                let png_uuid = png_u;
                let svg_uuid = svg_u;
                insert_test_account(conn, acct.as_str())?;
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'Inline CID test', '', '2026-12-05T10:00:00Z',
                               1000, 0, 0, 1, 1000, 1000)",
                    params![tid_c.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        from_name, from_address, to_json, cc_json,
                        subject, snippet, received_at, received_at_ms,
                        size_bytes, is_unread, is_starred, has_attachments,
                        body_state, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, 'inbox',
                               'Sender', 'sender@example.test', '[]', '[]',
                               'Inline CID test', '', '2026-12-05T10:00:00Z', 1000,
                               512, 0, 0, 1, 'Cached', 1000, 1000)",
                    params![mid_c.as_str(), acct.as_str(), tid_c.as_str()],
                )?;
                // Cached inline PNG
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES (?1, ?2, ?3, '<Logo@Example.COM>', 'logo.png',
                               'image/png', 12, 1, ?4, 'Cached')",
                    params![a1.as_str(), acct.as_str(), mid_c.as_str(), png_uuid],
                )?;
                // Cached inline SVG (should be rejected by raster check)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES (?1, ?2, ?3, '<Evil@Example.COM>', 'evil.svg',
                               'image/svg+xml', 64, 1, ?4, 'Cached')",
                    params![a2.as_str(), acct.as_str(), mid_c.as_str(), svg_uuid],
                )?;
                // Non-inline attachment (must be excluded by inline query, included by thread detail)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES (?1, ?2, ?3, '<Doc@Example.COM>', 'doc.pdf',
                               'application/pdf', 100, 0, NULL, 'RemoteOnly')",
                    params![a3.as_str(), acct.as_str(), mid_c.as_str()],
                )?;
                // RemoteOnly inline attachment (must be excluded by both queries)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES (?1, ?2, ?3, '<Remote@Example.COM>', 'remote.png',
                               'image/png', 100, 1, NULL, 'RemoteOnly')",
                    params![a4.as_str(), acct.as_str(), mid_c.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("seed inline cids");
    }

    let aid_q = acct_id.clone();
    let mid_q = mid.clone();
    let rows = store
        .read_pool()
        .read("load_inline_cid_attachments", move |conn| {
            load_inline_cid_attachments_sync(conn, &aid_q, &mid_q)
        })
        .await
        .expect("query inline cid rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].content_id, "<Logo@Example.COM>");
    assert_eq!(rows[1].content_id, "<Evil@Example.COM>");

    // Verified blob read accepts valid UUID and rejects traversal UUID.
    assert_eq!(
        paths
            .read_blob_verified(&acct_id, &mid, &png_blob_uuid)
            .expect("read png"),
        Some(png_bytes.clone())
    );
    assert!(
        paths
            .read_blob_verified(&acct_id, &mid, "../escape")
            .is_err()
    );

    // SVG is rejected by raster validator while PNG is accepted.
    let svg_read = paths
        .read_blob_verified(&acct_id, &mid, &svg_blob_uuid)
        .expect("read svg")
        .expect("svg bytes present");
    assert!(mail_render::document::is_safe_raster_image(&png_bytes));
    assert!(!mail_render::document::is_safe_raster_image(&svg_read));

    // `load_thread_detail_sync` includes ONLY non-inline (`is_inline = 0`) attachments.
    let tid_q = tid.clone();
    let detail = store
        .read_pool()
        .read("load_thread_detail_non_inline", move |conn| {
            load_thread_detail_sync(conn, &tid_q, StandardFolder::Inbox)
        })
        .await
        .expect("query thread detail")
        .expect("thread exists");
    assert_eq!(detail.messages[0].attachments.len(), 1);
    assert_eq!(
        detail.messages[0].attachments[0].attachment_id,
        non_inline_pdf_att_id
    );
    assert_eq!(detail.messages[0].attachments[0].filename, "doc.pdf");

    // `load_attachment_fetch_target_sync` excludes inline CID rows and returns non-inline rows.
    let aid_q1 = acct_id.clone();
    let mid_q1 = mid.clone();
    let inline_att_q = inline_png_att_id.clone();
    let inline_target = store
        .read_pool()
        .read("load_inline_att_target", move |conn| {
            crate::store::load_attachment_fetch_target_sync(conn, &aid_q1, &mid_q1, &inline_att_q)
        })
        .await
        .expect("query inline target");
    assert!(inline_target.is_none());

    let aid_q2 = acct_id.clone();
    let mid_q2 = mid.clone();
    let non_inline_att_q = non_inline_pdf_att_id.clone();
    let non_inline_target = store
        .read_pool()
        .read("load_non_inline_att_target", move |conn| {
            crate::store::load_attachment_fetch_target_sync(
                conn,
                &aid_q2,
                &mid_q2,
                &non_inline_att_q,
            )
        })
        .await
        .expect("query non-inline target");
    assert_eq!(
        non_inline_target.map(|t| t.filename),
        Some(String::from("doc.pdf"))
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn core_handle_load_inline_cid_blobs_filters_raster_handles_partial_failure_and_rejects_after_shutdown()
 {
    use std::sync::Arc;

    use crate::credentials::InMemoryCredentialStore;
    use crate::error::CoreError;
    use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use crate::service::CoreHandle;

    struct NoopImap;
    impl ImapBackend for NoopImap {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
    }
    struct NoopSmtp;
    impl SmtpBackend for NoopSmtp {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let (root, paths) = temp_paths("core-load-inline-cid-blobs");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    let png_bytes = {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 128, 255, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode 1x1 png");
        buf.into_inner()
    };
    let svg_bytes = b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec();
    let png_uuid = uuid::Uuid::now_v7().to_string();
    let svg_uuid = uuid::Uuid::now_v7().to_string();
    let missing_uuid = uuid::Uuid::now_v7().to_string();

    // Seed DB + local blobs before booting CoreHandle.
    {
        let store = SqliteStore::open(paths.clone()).await.expect("open store");
        paths
            .write_blob_atomic(&acct_id, &mid, &png_uuid, &png_bytes)
            .expect("write png");
        paths
            .write_blob_atomic(&acct_id, &mid, &svg_uuid, &svg_bytes)
            .expect("write svg");

        let acct = acct_id.clone();
        let tid_c = tid.clone();
        let mid_c = mid.clone();
        let png_u = png_uuid.clone();
        let svg_u = svg_uuid.clone();
        let miss_u = missing_uuid.clone();
        store
            .write_immediate("seed_service_cid", move |conn| {
                insert_test_account(conn, acct.as_str())?;
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'CID service', '', '2026-12-05T10:00:00Z',
                               1000, 0, 0, 1, 1000, 1000)",
                    params![tid_c.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        from_name, from_address, to_json, cc_json,
                        subject, snippet, received_at, received_at_ms,
                        size_bytes, is_unread, is_starred, has_attachments,
                        body_state, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, 'inbox',
                               'Sender', 'sender@example.test', '[]', '[]',
                               'CID service', '', '2026-12-05T10:00:00Z', 1000,
                               512, 0, 0, 1, 'Cached', 1000, 1000)",
                    params![mid_c.as_str(), acct.as_str(), tid_c.as_str()],
                )?;
                // Valid inline PNG
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES ('s-1', ?1, ?2, '<Logo%40Example.COM>', 'logo.png',
                               'image/png', 12, 1, ?3, 'Cached')",
                    params![acct.as_str(), mid_c.as_str(), png_u],
                )?;
                // Inline SVG (must be filtered out)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES ('s-2', ?1, ?2, '<Evil@Example.COM>', 'evil.svg',
                               'image/svg+xml', 44, 1, ?3, 'Cached')",
                    params![acct.as_str(), mid_c.as_str(), svg_u],
                )?;
                // Missing blob file on disk (partial failure must not abort valid PNG)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES ('s-3', ?1, ?2, '<Missing@Example.COM>', 'missing.png',
                               'image/png', 12, 1, ?3, 'Cached')",
                    params![acct.as_str(), mid_c.as_str(), miss_u],
                )?;
                // Bad blob_uuid with ADS colon (partial error must not abort valid PNG)
                conn.execute(
                    "INSERT INTO attachments (
                        attachment_id, account_id, message_id, content_id, filename,
                        mime_type, size_bytes, is_inline, blob_uuid, blob_state
                     ) VALUES ('s-4', ?1, ?2, '<Bad@Example.COM>', 'bad.png',
                               'image/png', 12, 1, 'bad:stream', 'Cached')",
                    params![acct.as_str(), mid_c.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("seed");
        store.shutdown().await.expect("close seed store");
    }

    let core = CoreHandle::boot_with_ports(
        paths,
        Arc::new(InMemoryCredentialStore::new()),
        Arc::new(NoopImap),
        Arc::new(NoopSmtp),
    )
    .await
    .expect("boot core");

    let blobs = core
        .load_inline_cid_blobs(&acct_id, &mid)
        .await
        .expect("load_inline_cid_blobs succeeds");
    assert_eq!(blobs.len(), 1);
    assert_eq!(blobs.get("logo@example.com"), Some(&png_bytes));
    assert!(!blobs.contains_key("evil@example.com"));
    assert!(!blobs.contains_key("missing@example.com"));
    assert!(!blobs.contains_key("bad@example.com"));

    core.shutdown().await.expect("shutdown");

    let post_shutdown = core
        .load_inline_cid_blobs(&acct_id, &mid)
        .await
        .expect_err("must reject after shutdown");
    assert!(matches!(
        post_shutdown,
        CoreError::Runtime {
            reason: "core_shut_down",
            ..
        }
    ));

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn thread_detail_deduplicates_gmail_and_self_sent_copies_preserving_precedence_and_attachments()
 {
    let (root, paths) = temp_paths("thread-detail-dedup");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();

    let r_inbox = MessageId::new_v7();
    let r_archive = MessageId::new_v7();
    let r_hdr_inbox = MessageId::new_v7();
    let r_cached_archive = MessageId::new_v7();
    let s_sent = MessageId::new_v7();
    let s_archive = MessageId::new_v7();
    let self_inbox = MessageId::new_v7();
    let self_sent = MessageId::new_v7();
    let self_archive = MessageId::new_v7();
    let null_rfc_a = MessageId::new_v7();
    let blank_rfc_b = MessageId::new_v7();
    let uid_none = MessageId::parse("01900000-0000-7000-8000-000000000001").unwrap();
    let uid_some = MessageId::parse("01900000-0000-7000-8000-000000000002").unwrap();

    let acct_s = acct_id.as_str().to_owned();
    let tid_s = tid.as_str().to_owned();
    let ids = (
        r_inbox.as_str().to_owned(),
        r_archive.as_str().to_owned(),
        r_hdr_inbox.as_str().to_owned(),
        r_cached_archive.as_str().to_owned(),
        s_sent.as_str().to_owned(),
        s_archive.as_str().to_owned(),
        self_inbox.as_str().to_owned(),
        self_sent.as_str().to_owned(),
        self_archive.as_str().to_owned(),
        null_rfc_a.as_str().to_owned(),
        blank_rfc_b.as_str().to_owned(),
        uid_none.as_str().to_owned(),
        uid_some.as_str().to_owned(),
    );

    store
        .write_immediate("seed_dedup_thread", move |conn| {
            insert_test_account(conn, &acct_s)?;
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 'Gmail thread', '', '2026-12-01T10:00:00Z', 7000, 1, 1, 13, 1000, 1000)",
                params![tid_s, acct_s],
            )?;
            let mut ins = conn.prepare(
                "INSERT INTO messages (
                    message_id, account_id, thread_id, standard_folder,
                    remote_folder_name, uidvalidity, uid, rfc_message_id,
                    from_name, from_address, to_json, cc_json,
                    subject, snippet, received_at, received_at_ms, size_bytes,
                    is_unread, is_starred, has_attachments, body_state,
                    created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                    'Sender', 'sender@example.test', '[]', '[]',
                    'Gmail thread', 'snip', '2026-12-01T10:00:00Z', ?9, 100,
                    ?10, ?11, ?12, ?13, ?9, ?9
                 )",
            )?;

            // 1. Received duplicate (both Cached): inbox wins over archive; OR-merge unread/starred ONLY,
            //    NOT has_attachments (archive has has_attachments=1 + row, inbox winner has 0).
            ins.execute(params![
                ids.0, acct_s, tid_s, "inbox", "INBOX", 1_i64, 10_i64, Some("rcvd@example.com"),
                1000_i64, 0_i64, 1_i64, 0_i64, "Cached"
            ])?;
            ins.execute(params![
                ids.1, acct_s, tid_s, "archive", "[Gmail]/All Mail", 2_i64, 10_i64,
                Some("RCVD@EXAMPLE.COM"), 1000_i64, 1_i64, 0_i64, 1_i64, "Cached"
            ])?;
            conn.execute(
                "INSERT INTO attachments (
                    attachment_id, account_id, message_id, filename, mime_type,
                    size_bytes, is_inline, blob_state
                 ) VALUES (?1, ?2, ?3, 'loser.pdf', 'application/pdf', 10, 0, 'RemoteOnly')",
                params![crate::domain::AttachmentId::new_v7().as_str(), acct_s, ids.1],
            )?;

            // 2. Received duplicate where Archive is Cached and Inbox is HeadersOnly -> Archive wins.
            ins.execute(params![
                ids.2, acct_s, tid_s, "inbox", "INBOX", 1_i64, 11_i64, Some("hdr@example.com"),
                2000_i64, 0_i64, 0_i64, 0_i64, "HeadersOnly"
            ])?;
            ins.execute(params![
                ids.3, acct_s, tid_s, "archive", "[Gmail]/All Mail", 2_i64, 11_i64,
                Some("hdr@example.com"), 2000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;

            // 3. Sent reply duplicate (mixed-case domain, Sent HeadersOnly vs Archive Cached) -> Sent wins.
            ins.execute(params![
                ids.4, acct_s, tid_s, "sent", "[Gmail]/Sent Mail", 3_i64, 20_i64,
                Some("reply@Gmail.COM"), 3000_i64, 0_i64, 0_i64, 0_i64, "HeadersOnly"
            ])?;
            ins.execute(params![
                ids.5, acct_s, tid_s, "archive", "[Gmail]/All Mail", 2_i64, 20_i64,
                Some("reply@gmail.com"), 3000_i64, 0_i64, 1_i64, 0_i64, "Cached"
            ])?;

            // 4. Self-sent (Inbox + Sent + Archive) -> Inbox in Inbox view, Sent in Sent/Archive views.
            ins.execute(params![
                ids.6, acct_s, tid_s, "inbox", "INBOX", 1_i64, 30_i64, Some("self@example.com"),
                4000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;
            ins.execute(params![
                ids.7, acct_s, tid_s, "sent", "[Gmail]/Sent Mail", 3_i64, 30_i64,
                Some("self@example.com"), 4000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;
            ins.execute(params![
                ids.8, acct_s, tid_s, "archive", "[Gmail]/All Mail", 2_i64, 30_i64,
                Some("self@example.com"), 4000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;

            // 5. NULL and blank rfc_message_id rows must stay distinct.
            ins.execute(params![
                ids.9, acct_s, tid_s, "inbox", "INBOX", 1_i64, 40_i64, None::<&str>,
                5000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;
            ins.execute(params![
                ids.10, acct_s, tid_s, "inbox", "INBOX", 1_i64, 41_i64, Some("   "),
                5100_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;

            // 6. uid IS NOT NULL beats uid IS NULL even when NULL row has smaller message_id.
            ins.execute(params![
                ids.11, acct_s, tid_s, "inbox", "INBOX", None::<i64>, None::<i64>,
                Some("uidpref@example.com"), 6000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;
            ins.execute(params![
                ids.12, acct_s, tid_s, "inbox", "INBOX", 1_i64, 50_i64,
                Some("uidpref@example.com"), 6000_i64, 0_i64, 0_i64, 0_i64, "Cached"
            ])?;

            Ok(())
        })
        .await
        .expect("seed dedup");

    for view in [
        StandardFolder::Inbox,
        StandardFolder::Sent,
        StandardFolder::Archive,
    ] {
        let tid_q = tid.clone();
        let detail = store
            .read_pool()
            .read("load_dedup_detail", move |conn| {
                load_thread_detail_sync(conn, &tid_q, view)
            })
            .await
            .expect("query")
            .expect("thread exists");

        assert_eq!(detail.messages.len(), 7, "view={view:?}");
        assert_eq!(detail.messages[0].message_id, r_inbox);
        assert_eq!(detail.messages[0].standard_folder, StandardFolder::Inbox);
        assert!(
            detail.messages[0].is_unread,
            "OR-merged from archive sibling"
        );
        assert!(detail.messages[0].is_starred, "preserved from inbox winner");
        assert!(
            !detail.messages[0].has_attachments && detail.messages[0].attachments.is_empty(),
            "has_attachments must not OR-merge from losing sibling without matching attachments"
        );
        assert_eq!(detail.messages[1].message_id, r_cached_archive);
        assert_eq!(detail.messages[1].standard_folder, StandardFolder::Archive);
        assert_eq!(detail.messages[2].message_id, s_sent);
        assert_eq!(detail.messages[2].standard_folder, StandardFolder::Sent);
        assert!(detail.messages[2].is_starred);
        if view == StandardFolder::Inbox {
            assert_eq!(detail.messages[3].message_id, self_inbox);
            assert_eq!(detail.messages[3].standard_folder, StandardFolder::Inbox);
        } else {
            assert_eq!(detail.messages[3].message_id, self_sent);
            assert_eq!(detail.messages[3].standard_folder, StandardFolder::Sent);
        }
        assert_eq!(detail.messages[4].message_id, null_rfc_a);
        assert_eq!(detail.messages[5].message_id, blank_rfc_b);
        assert_eq!(detail.messages[6].message_id, uid_some);
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}
