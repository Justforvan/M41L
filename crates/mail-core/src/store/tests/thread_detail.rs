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
                    (ids.0.as_str(), "inbox", "Alice", "alice@example.test", 1000_i64, 0_i64, "First inbox"),
                    (ids.1.as_str(), "sent", "Me", "me@example.test", 2000_i64, 0_i64, "Inline sent reply"),
                    (ids.2.as_str(), "trash", "Bob", "bob@example.test", 3000_i64, 0_i64, "Trashed msg"),
                    (ids.3.as_str(), "junk", "Spam", "spam@example.test", 4000_i64, 1_i64, "Junk msg"),
                    (ids.4.as_str(), "inbox", "Alice", "alice@example.test", 5000_i64, 1_i64, "Latest inbox"),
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
                        params![mid, acct.as_str(), tid_c.as_str(), folder, from_name, from_addr, body, ts, unread],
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
    assert_eq!(inbox_detail.messages[1].standard_folder, StandardFolder::Sent);
    assert_eq!(inbox_detail.messages[1].to_addresses, vec!["me@example.test"]);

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
        trash_detail.messages.iter().map(|m| m.message_id.clone()).collect::<Vec<_>>(),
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
        junk_detail.messages.iter().map(|m| m.message_id.clone()).collect::<Vec<_>>(),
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
    assert_eq!(reject_err, CoreError::Validation("Message body unavailable"));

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
