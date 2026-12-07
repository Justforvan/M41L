//! Integration tests for Story 2.5 FTS5 queries: disposal exclusion, cross-account orthogonal
//! filters, `unread_count`, special FTS5 characters, and `HeadersOnly -> Cached` upgrades.

use super::fts::make_parsed_msg;
use super::{insert_test_account, temp_paths};
use crate::domain::{AccountId, MailboxScope, StandardFolder, ThreadListQuery};
use crate::store::{SqliteStore, query_thread_list_page_sync};
use crate::sync::ingest::BodyState;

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
    assert_eq!(
        all_starred_invoice.rows[2].subject,
        "Invoice #101 -urgent \"quoted\""
    );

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
            assert_eq!(
                page.total_count, 1,
                "query `{raw_query}` should match 1 thread"
            );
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
    assert!(
        whitespace_page.total_count >= 2,
        "whitespace-only query acts as unfiltered"
    );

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
