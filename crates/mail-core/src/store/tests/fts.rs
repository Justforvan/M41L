//! Unit and integration tests for Story 2.5: schema v4 FTS5 migration, backfill, delete trigger,
//! body sanitization, special-char escaping, disposal exclusion, orthogonal filtering, and upgrades.

use rusqlite::{Connection as SyncConnection, params};

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, MailboxScope, MessageId, StandardFolder, ThreadId, ThreadListQuery,
    ThreadTriageAction,
};
use crate::store::fts::{MAX_FTS_BODY_BYTES, build_fts_match_query, sanitize_fts_body};
use crate::store::{
    LATEST_SCHEMA_VERSION, MIGRATION_0001_INIT, MIGRATION_0002_MAILBOX_SYNC,
    MIGRATION_0003_PENDING_OPS, SqliteStore, query_thread_list_page_sync,
};
use crate::sync::ingest::{BodyState, ParsedMessage};

#[allow(clippy::too_many_arguments)]
fn make_parsed_msg(
    folder: StandardFolder,
    remote_folder: &str,
    uid: u32,
    from_name: &str,
    from_address: &str,
    subject: &str,
    received_at_ms: i64,
    is_unread: bool,
    is_starred: bool,
    body_state: BodyState,
    raw_plain: Option<&str>,
    raw_html: Option<&str>,
) -> ParsedMessage {
    ParsedMessage {
        message_id: MessageId::new_v7(),
        standard_folder: folder,
        remote_folder_name: remote_folder.to_owned(),
        uidvalidity: 100,
        uid,
        rfc_message_id: Some(format!("<msg-{uid}-{received_at_ms}@example.test>")),
        in_reply_to: None,
        references: Vec::new(),
        from_name: from_name.to_owned(),
        from_address: from_address.to_owned(),
        to_addresses: vec![String::from("me@example.test")],
        cc_addresses: Vec::new(),
        delivered_to: None,
        reply_to: None,
        subject: subject.to_owned(),
        snippet: String::from("snippet"),
        received_at: String::from("2026-12-03T10:00:00Z"),
        received_at_ms,
        size_bytes: 512,
        is_unread,
        is_starred,
        has_attachments: false,
        body_state,
        bodystructure_json: None,
        raw_html: raw_html.map(str::to_owned),
        raw_plain: raw_plain.map(str::to_owned),
        attachments: Vec::new(),
    }
}

#[test]
fn build_fts_match_query_escapes_special_syntax_and_handles_whitespace() {
    assert_eq!(build_fts_match_query(""), None);
    assert_eq!(build_fts_match_query("   \t\r\n  "), None);
    assert_eq!(
        build_fts_match_query("alice@corp.com"),
        Some(String::from("\"alice@corp.com\""))
    );
    assert_eq!(
        build_fts_match_query("-urgent \"quoted\" NOT OR NEAR (foo):* ^bar"),
        Some(String::from(
            "\"-urgent\" \"\"\"quoted\"\"\" \"NOT\" \"OR\" \"NEAR\" \"(foo):*\" \"^bar\""
        ))
    );
}

#[test]
fn sanitize_fts_body_truncates_multibyte_utf8_at_256kb_boundary() {
    let prefix = "invoice-needle ";
    // 3-byte UTF-8 char '€' repeated to exceed 256 KB (~300 KB).
    let mut big = String::with_capacity(310_000);
    big.push_str(prefix);
    while big.len() < 300_000 {
        big.push('€');
    }
    big.push_str(" unreachable-tail-token");

    let sanitized = sanitize_fts_body(Some(&big), None);
    assert!(sanitized.len() <= MAX_FTS_BODY_BYTES);
    assert!(sanitized.len() >= MAX_FTS_BODY_BYTES - 3);
    assert!(sanitized.starts_with(prefix));
    assert!(!sanitized.contains("unreachable-tail-token"));

    // HTML-only fallback strips tags/styles/scripts and decodes entities.
    let html = "<style>.a{color:red}</style><script>bad()</script><p>Quarterly&nbsp;<b>Report &amp; Plan</b></p>";
    let html_sanitized = sanitize_fts_body(Some("   "), Some(html));
    assert!(html_sanitized.contains("Quarterly"));
    assert!(html_sanitized.contains("Report & Plan"));
    assert!(!html_sanitized.contains("color:red"));
    assert!(!html_sanitized.contains("bad()"));

    // HeadersOnly / empty inputs return empty string.
    assert_eq!(sanitize_fts_body(None, None), "");
}

#[tokio::test]
async fn migration_v3_to_v4_creates_backup_and_backfills_headers_plain_and_html_messages() {
    let (root, paths) = temp_paths("v3-to-v4");
    paths.ensure_protected_dirs().expect("dirs");

    let acct_id = AccountId::new_v7();
    let t_hdr = ThreadId::new_v7();
    let t_plain = ThreadId::new_v7();
    let t_html = ThreadId::new_v7();
    let m_hdr = MessageId::new_v7();
    let m_plain = MessageId::new_v7();
    let m_html = MessageId::new_v7();

    // Seed a real v3 database before opening SqliteStore (which migrates to v4).
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v3 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("fk on");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch(MIGRATION_0003_PENDING_OPS).expect("v3");
        conn.execute_batch("PRAGMA user_version = 3;").expect("ver 3");

        insert_test_account(&conn, acct_id.as_str()).expect("acct");
        for (tid, ts) in [(&t_hdr, 1000_i64), (&t_plain, 2000), (&t_html, 3000)] {
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, '', '', '2026-12-01T00:00:00Z', ?3, 1, 0, 1, ?3, ?3)",
                params![tid.as_str(), acct_id.as_str(), ts],
            )
            .expect("thread");
        }

        // 1. HeadersOnly message (>90d)
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state,
                created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, 'inbox', 'Legacy Sender', 'legacy@corp.test',
                      'Archive Charter', '', '2025-01-01T00:00:00Z', 1000, 256,
                      1, 0, 0, 'HeadersOnly', 1000, 1000)",
            params![m_hdr.as_str(), acct_id.as_str(), t_hdr.as_str()],
        )
        .expect("hdr msg");

        // 2. Cached plain-text message
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state,
                created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, 'inbox', 'Plain Alice', 'alice@corp.test',
                      'Budget Sync', 'Plain snippet', '2026-12-01T00:00:00Z', 2000, 512,
                      1, 0, 0, 'Cached', 2000, 2000)",
            params![m_plain.as_str(), acct_id.as_str(), t_plain.as_str()],
        )
        .expect("plain msg");
        conn.execute(
            "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
             VALUES (?1, NULL, 'Quarterly plainneedle forecast', 2000)",
            params![m_plain.as_str()],
        )
        .expect("plain body");

        // 3. Cached HTML-only message
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state,
                created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, 'inbox', 'HTML Bob', 'bob@corp.test',
                      'Design Update', 'HTML snippet', '2026-12-02T00:00:00Z', 3000, 512,
                      1, 0, 0, 'Cached', 3000, 3000)",
            params![m_html.as_str(), acct_id.as_str(), t_html.as_str()],
        )
        .expect("html msg");
        conn.execute(
            "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms)
             VALUES (?1, '<style>body{display:none}</style><p>Hello <b>htmlneedle</b> team</p>', NULL, 3000)",
            params![m_html.as_str()],
        )
        .expect("html body");
    }

    let store = SqliteStore::open(paths.clone()).await.expect("migrate to v4");
    assert!(
        paths.db_backup_path().exists(),
        "v3 -> v4 migration must create pre-migration backup"
    );

    let (version, fts_count): (u32, i64) = store
        .read_pool()
        .read("check_v4", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))?;
            Ok((ver, cnt))
        })
        .await
        .expect("check v4");
    assert_eq!(version, LATEST_SCHEMA_VERSION);
    assert_eq!(fts_count, 3);

    // Search HeadersOnly by subject, Cached plain by sender & body, Cached HTML by sender & stripped body.
    for (term, expected_tid) in [
        ("Charter", t_hdr.clone()),
        ("Plain Alice", t_plain.clone()),
        ("plainneedle", t_plain.clone()),
        ("bob@corp.test", t_html.clone()),
        ("htmlneedle", t_html.clone()),
    ] {
        let page = store
            .read_pool()
            .read("search_backfilled", move |conn| {
                query_thread_list_page_sync(
                    conn,
                    &ThreadListQuery {
                        scope: MailboxScope::AllMailboxes,
                        folder: StandardFolder::Inbox,
                        unread_only: false,
                        starred_only: false,
                        search_query: Some(term.to_owned()),
                        offset: 0,
                        limit: 20,
                    },
                )
            })
            .await
            .expect("search");
        assert_eq!(page.total_count, 1, "term={term}");
        assert_eq!(page.rows[0].thread_id, expected_tid, "term={term}");
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn delete_trigger_cleans_fts_on_expunge_and_account_cascade() {
    let (root, paths) = temp_paths("fts-delete-trigger");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct1 = AccountId::new_v7();
    let acct2 = AccountId::new_v7();
    let (a1, a2) = (acct1.as_str().to_owned(), acct2.as_str().to_owned());
    store
        .write_immediate("seed_accts", move |conn| {
            insert_test_account(conn, &a1)?;
            insert_test_account(conn, &a2)?;
            Ok(())
        })
        .await
        .expect("seed accounts");

    let trash_msg = make_parsed_msg(
        StandardFolder::Trash,
        "Trash",
        10,
        "Trash Sender",
        "trash@example.test",
        "Expunge Me",
        1000,
        true,
        false,
        BodyState::Cached,
        Some("expungetoken body"),
        None,
    );
    let cascade_msg = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        11,
        "Cascade Sender",
        "cascade@example.test",
        "Account Gone",
        2000,
        true,
        false,
        BodyState::Cached,
        Some("cascadetoken body"),
        None,
    );

    store
        .ingest_parsed_messages(&acct1, vec![trash_msg])
        .await
        .expect("ingest trash");
    store
        .ingest_parsed_messages(&acct2, vec![cascade_msg])
        .await
        .expect("ingest cascade");

    // ExpungeFromTrash deletes the Trash message -> trigger removes it from messages_fts.
    let trash_page = store
        .read_pool()
        .read("find_trash", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Trash,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("expungetoken")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("trash search");
    assert_eq!(trash_page.total_count, 1);
    let trash_tid = trash_page.rows[0].thread_id.clone();

    store
        .apply_thread_triage(
            &acct1,
            &trash_tid,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge");

    // Delete acct2 -> ON DELETE CASCADE deletes messages -> trigger removes from messages_fts.
    store.delete_account(&acct2).await.expect("delete acct2");

    let remaining_fts: i64 = store
        .read_pool()
        .read("fts_remaining", |conn| {
            conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
        })
        .await
        .expect("count fts");
    assert_eq!(remaining_fts, 0, "zero leaked rows in messages_fts");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn disposal_exclusion_cross_account_orthogonal_filters_special_chars_and_upgrade() {
    let (root, paths) = temp_paths("fts-full-matrix");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct1 = AccountId::new_v7();
    let acct2 = AccountId::new_v7();
    let (a1, a2) = (acct1.as_str().to_owned(), acct2.as_str().to_owned());
    store
        .write_immediate("seed_accts", move |conn| {
            insert_test_account(conn, &a1)?;
            insert_test_account(conn, &a2)?;
            Ok(())
        })
        .await
        .expect("seed accounts");

    // 1. Disposal exclusion: same thread has Inbox msg ("hello") + Trash msg ("secrettrash") + Junk msg ("secretjunk").
    let inbox_root = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        1,
        "Alice",
        "alice@corp.com",
        "Hello Thread",
        1000,
        false,
        false,
        BodyState::Cached,
        Some("hello visible body"),
        None,
    );
    let root_rfc_id = inbox_root.rfc_message_id.clone();
    let mut trash_reply = make_parsed_msg(
        StandardFolder::Trash,
        "Trash",
        2,
        "Alice",
        "alice@corp.com",
        "Re: Hello Thread",
        2000,
        true,
        false,
        BodyState::Cached,
        Some("secrettrash body"),
        None,
    );
    trash_reply.in_reply_to = root_rfc_id.clone();
    let mut junk_reply = make_parsed_msg(
        StandardFolder::Junk,
        "Junk",
        3,
        "Spammer",
        "spam@junk.test",
        "Re: Hello Thread",
        3000,
        true,
        false,
        BodyState::Cached,
        Some("secretjunk body"),
        None,
    );
    junk_reply.in_reply_to = root_rfc_id;

    // 2. Orthogonal cross-account invoice messages across acct1 and acct2.
    let a1_unread_starred = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        10,
        "Billing",
        "billing@corp.com",
        "Invoice #101 -urgent \"quoted\"",
        4000,
        true,
        true,
        BodyState::Cached,
        Some("invoice alpha payment"),
        None,
    );
    let a1_read_starred = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        11,
        "Billing",
        "billing@corp.com",
        "Invoice #102",
        5000,
        false,
        true,
        BodyState::Cached,
        Some("invoice beta paid"),
        None,
    );
    let a2_unread_starred = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        20,
        "Finance",
        "finance@other.com",
        "Invoice #201",
        6000,
        true,
        true,
        BodyState::Cached,
        Some("invoice gamma due"),
        None,
    );
    let a2_unread_unstarred = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        21,
        "Finance",
        "finance@other.com",
        "Invoice #202",
        7000,
        true,
        false,
        BodyState::Cached,
        Some("invoice delta pending"),
        None,
    );

    // 3. HeadersOnly message that will later be upgraded to Cached.
    let hdr_msg = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        30,
        "Old Sender",
        "old@corp.com",
        "Upgradeable Header",
        8000,
        false,
        false,
        BodyState::HeadersOnly,
        None,
        None,
    );

    store
        .ingest_parsed_messages(
            &acct1,
            vec![
                inbox_root,
                trash_reply,
                junk_reply,
                a1_unread_starred,
                a1_read_starred,
            ],
        )
        .await
        .expect("ingest acct1");
    store
        .ingest_parsed_messages(
            &acct2,
            vec![a2_unread_starred, a2_unread_unstarred, hdr_msg],
        )
        .await
        .expect("ingest acct2");

    // Disposal exclusion: secrettrash / secretjunk never match in Inbox, only in Trash / Junk.
    let inbox_trash_hit = store
        .read_pool()
        .read("inbox_no_trash", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("secrettrash")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("inbox no trash");
    assert_eq!(inbox_trash_hit.total_count, 0);

    let trash_hit = store
        .read_pool()
        .read("trash_has_secret", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Trash,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("secrettrash")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("trash hit");
    assert_eq!(trash_hit.total_count, 1);

    let inbox_junk_hit = store
        .read_pool()
        .read("inbox_no_junk", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("secretjunk")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("inbox no junk");
    assert_eq!(inbox_junk_hit.total_count, 0);

    let junk_hit = store
        .read_pool()
        .read("junk_has_secret", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Junk,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("secretjunk")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("junk hit");
    assert_eq!(junk_hit.total_count, 1);

    // Cross-account orthogonal composition: AllMailboxes + Starred + "invoice" (unread_only=false vs true).
    let all_starred_invoice = store
        .read_pool()
        .read("all_starred_invoice", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: true,
                    search_query: Some(String::from("invoice")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("all starred invoice");
    assert_eq!(all_starred_invoice.total_count, 3);
    assert_eq!(all_starred_invoice.unread_count, 2);
    assert_eq!(all_starred_invoice.rows[0].subject, "Invoice #201");
    assert_eq!(all_starred_invoice.rows[1].subject, "Invoice #102");
    assert_eq!(all_starred_invoice.rows[2].subject, "Invoice #101 -urgent \"quoted\"");

    let all_unread_starred_invoice = store
        .read_pool()
        .read("all_unread_starred_invoice", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: true,
                    starred_only: true,
                    search_query: Some(String::from("invoice")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("all unread starred invoice");
    assert_eq!(all_unread_starred_invoice.total_count, 2);
    assert_eq!(all_unread_starred_invoice.unread_count, 2);
    assert_eq!(all_unread_starred_invoice.rows[0].subject, "Invoice #201");
    assert_eq!(
        all_unread_starred_invoice.rows[1].subject,
        "Invoice #101 -urgent \"quoted\""
    );

    // Single-account scope restricts to acct1 only.
    let acct1_for_q = acct1.clone();
    let acct1_only = store
        .read_pool()
        .read("acct1_only", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::Account(acct1_for_q),
                    folder: StandardFolder::Inbox,
                    unread_only: true,
                    starred_only: true,
                    search_query: Some(String::from("invoice")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("acct1 only");
    assert_eq!(acct1_only.total_count, 1);
    assert_eq!(acct1_only.unread_count, 1);
    assert_eq!(
        acct1_only.rows[0].subject,
        "Invoice #101 -urgent \"quoted\""
    );

    // Special FTS5 syntax chars execute cleanly AND match sender/subject tokens accurately.
    for (raw_query, expected_subject) in [
        ("alice@corp.com", Some("Hello Thread")),
        ("-urgent", Some("Invoice #101 -urgent \"quoted\"")),
        ("\"quoted\"", Some("Invoice #101 -urgent \"quoted\"")),
        ("NOT OR NEAR (foo):*", None),
    ] {
        let q = raw_query.to_owned();
        let page = store
            .read_pool()
            .read("special_fts", move |conn| {
                query_thread_list_page_sync(
                    conn,
                    &ThreadListQuery {
                        scope: MailboxScope::AllMailboxes,
                        folder: StandardFolder::Inbox,
                        unread_only: false,
                        starred_only: false,
                        search_query: Some(q),
                        offset: 0,
                        limit: 10,
                    },
                )
            })
            .await
            .unwrap_or_else(|e| panic!("query `{raw_query}` must not fail: {e:?}"));
        if let Some(subj) = expected_subject {
            assert_eq!(page.total_count, 1, "query `{raw_query}` should match 1 thread");
            assert_eq!(page.rows[0].subject, subj, "query `{raw_query}`");
        } else {
            assert_eq!(page.total_count, 0, "query `{raw_query}`");
        }
    }
    let whitespace_page = store
        .read_pool()
        .read("whitespace_fts", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("   ")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("whitespace query");
    assert!(whitespace_page.total_count >= 2, "whitespace-only query acts as unfiltered");

    // HeadersOnly -> Cached upgrade updates messages_fts without duplicating rows.
    let before_upgrade = store
        .read_pool()
        .read("before_upgrade", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("upgradedbodytoken")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("before upgrade");
    assert_eq!(before_upgrade.total_count, 0);

    let upgraded_msg = make_parsed_msg(
        StandardFolder::Inbox,
        "INBOX",
        30,
        "Old Sender",
        "old@corp.com",
        "Upgradeable Header",
        8000,
        false,
        false,
        BodyState::Cached,
        Some("contains upgradedbodytoken now"),
        None,
    );
    store
        .ingest_parsed_messages(&acct2, vec![upgraded_msg])
        .await
        .expect("upgrade ingest");

    let after_upgrade = store
        .read_pool()
        .read("after_upgrade", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: Some(String::from("upgradedbodytoken")),
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("after upgrade");
    assert_eq!(after_upgrade.total_count, 1);
    assert_eq!(after_upgrade.rows[0].subject, "Upgradeable Header");

    let fts_rows_for_uid30: i64 = store
        .read_pool()
        .read("count_uid30_fts", |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE subject = 'Upgradeable Header'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .expect("count fts uid30");
    assert_eq!(
        fts_rows_for_uid30, 1,
        "HeadersOnly -> Cached upgrade must not duplicate messages_fts rows"
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
