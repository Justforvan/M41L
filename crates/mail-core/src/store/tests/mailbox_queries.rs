//! Unit and integration tests for `ReadPool`-backed mailbox list, folder counts, and unread counts.

use std::time::Instant;

use rusqlite::{Connection as SyncConnection, params};

use super::temp_paths;
use crate::domain::{
    AccountId, MailboxScope, MessageId, StandardFolder, ThreadId, ThreadListQuery,
};
use crate::store::{
    SqliteStore, query_account_unread_counts_sync, query_folder_counts_sync,
    query_thread_list_page_sync,
};

fn insert_named_account(
    conn: &SyncConnection,
    account_id: &str,
    display_name: &str,
    created_at_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO accounts (
            account_id, display_name, provider_kind,
            imap_host, imap_port, imap_tls_mode, imap_username,
            smtp_host, smtp_port, smtp_tls_mode, smtp_username,
            auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
            initial_sync_completed, created_at, created_at_ms, updated_at, updated_at_ms
        ) VALUES (?1, ?2, 'custom', 'imap.example.test', 993, 'implicit_tls', 'u',
                  'smtp.example.test', 587, 'required_starttls', 'u', 0, 'sender_identity',
                  '5m', 1, 1, '2026-11-30T00:00:00Z', ?3, '2026-11-30T00:00:00Z', ?3)",
        params![account_id, display_name, created_at_ms],
    )?;
    Ok(())
}

fn insert_thread(
    conn: &SyncConnection,
    thread_id: &str,
    account_id: &str,
    latest_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO threads (
            thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms
        ) VALUES (?1, ?2, '', '', '2026-12-01T00:00:00Z', ?3, 0, 0, 1, ?3, ?3)",
        params![thread_id, account_id, latest_ms],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_message(
    conn: &SyncConnection,
    message_id: &str,
    account_id: &str,
    thread_id: &str,
    folder: StandardFolder,
    from_name: &str,
    from_address: &str,
    subject: &str,
    snippet: &str,
    received_at: &str,
    received_at_ms: i64,
    is_unread: bool,
    is_starred: bool,
    has_attachments: bool,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO messages (
            message_id, account_id, thread_id, standard_folder,
            from_name, from_address, subject, snippet,
            received_at, received_at_ms, size_bytes,
            is_unread, is_starred, has_attachments, body_state,
            created_at_ms, updated_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 512, ?11, ?12, ?13, 'Cached', ?10, ?10)",
        params![
            message_id,
            account_id,
            thread_id,
            folder.as_db_str(),
            from_name,
            from_address,
            subject,
            snippet,
            received_at,
            received_at_ms,
            i64::from(is_unread),
            i64::from(is_starred),
            i64::from(has_attachments),
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn unified_all_mailboxes_merges_interleaved_accounts_and_handles_empty() {
    let (root, paths) = temp_paths("mailbox-all-merge");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct_a = AccountId::new_v7();
    let acct_b = AccountId::new_v7();
    let t1 = ThreadId::new_v7();
    let t2 = ThreadId::new_v7();
    let t3 = ThreadId::new_v7();

    let (a_str, b_str) = (acct_a.as_str().to_owned(), acct_b.as_str().to_owned());
    let (t1_s, t2_s, t3_s) = (
        t1.as_str().to_owned(),
        t2.as_str().to_owned(),
        t3.as_str().to_owned(),
    );

    store
        .write_immediate("seed_interleaved", move |conn| {
            insert_named_account(conn, &a_str, "Work", 100)?;
            insert_named_account(conn, &b_str, "Personal", 200)?;
            insert_thread(conn, &t1_s, &a_str, 1_000)?;
            insert_thread(conn, &t2_s, &b_str, 2_000)?;
            insert_thread(conn, &t3_s, &a_str, 3_000)?;

            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &a_str,
                &t1_s,
                StandardFolder::Inbox,
                "Alice",
                "alice@work.test",
                "Oldest",
                "First msg",
                "2026-12-01T08:00:00Z",
                1_000,
                false,
                false,
                false,
            )?;
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &b_str,
                &t2_s,
                StandardFolder::Inbox,
                "Bob",
                "bob@personal.test",
                "Middle",
                "Second msg",
                "2026-12-01T09:00:00Z",
                2_000,
                true,
                false,
                true,
            )?;
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &a_str,
                &t3_s,
                StandardFolder::Inbox,
                "Carol",
                "carol@work.test",
                "Newest",
                "Third msg",
                "2026-12-01T10:00:00Z",
                3_000,
                true,
                true,
                false,
            )?;
            Ok(())
        })
        .await
        .expect("seed");

    let page = store
        .read_pool()
        .read("test_all_merge", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("query all");

    assert_eq!(page.total_count, 3);
    assert_eq!(page.offset, 0);
    assert_eq!(page.rows.len(), 3);
    assert_eq!(page.rows[0].thread_id, t3);
    assert_eq!(page.rows[0].account_display_name, "Work");
    assert_eq!(page.rows[1].thread_id, t2);
    assert_eq!(page.rows[1].account_display_name, "Personal");
    assert!(page.rows[1].has_attachments);
    assert_eq!(page.rows[2].thread_id, t1);
    assert_eq!(page.rows[2].account_display_name, "Work");

    // Empty Drafts returns clean empty page without error.
    let drafts = store
        .read_pool()
        .read("test_empty_drafts", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Drafts,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("query drafts");
    assert_eq!(drafts.total_count, 0);
    assert_eq!(drafts.offset, 0);
    assert!(drafts.rows.is_empty());

    // Single-account scope isolation in list_threads_page and folder_counts.
    let acct_a_page = store
        .read_pool()
        .read("test_acct_a_page", {
            let acct_a = acct_a.clone();
            move |conn| {
                query_thread_list_page_sync(
                    conn,
                    &ThreadListQuery {
                        scope: MailboxScope::Account(acct_a),
                        folder: StandardFolder::Inbox,
                        unread_only: false,
                        starred_only: false,
                        search_query: None,
                        offset: 0,
                        limit: 50,
                    },
                )
            }
        })
        .await
        .expect("acct_a page");
    assert_eq!(acct_a_page.total_count, 2);
    assert_eq!(acct_a_page.rows.len(), 2);
    assert_eq!(acct_a_page.rows[0].thread_id, t3);
    assert_eq!(acct_a_page.rows[1].thread_id, t1);

    let acct_b_page = store
        .read_pool()
        .read("test_acct_b_page", {
            let acct_b = acct_b.clone();
            move |conn| {
                query_thread_list_page_sync(
                    conn,
                    &ThreadListQuery {
                        scope: MailboxScope::Account(acct_b),
                        folder: StandardFolder::Inbox,
                        unread_only: false,
                        starred_only: false,
                        search_query: None,
                        offset: 0,
                        limit: 50,
                    },
                )
            }
        })
        .await
        .expect("acct_b page");
    assert_eq!(acct_b_page.total_count, 1);
    assert_eq!(acct_b_page.rows[0].thread_id, t2);

    let acct_a_counts = store
        .read_pool()
        .read("test_acct_a_counts", {
            let acct_a = acct_a.clone();
            move |conn| query_folder_counts_sync(conn, &MailboxScope::Account(acct_a))
        })
        .await
        .expect("acct_a counts");
    assert_eq!(acct_a_counts.inbox, 2);
    assert_eq!(acct_a_counts.sent, 0);

    let acct_b_counts = store
        .read_pool()
        .read("test_acct_b_counts", {
            let acct_b = acct_b.clone();
            move |conn| query_folder_counts_sync(conn, &MailboxScope::Account(acct_b))
        })
        .await
        .expect("acct_b counts");
    assert_eq!(acct_b_counts.inbox, 1);

    // Positive per-account unread counts (t3 unread on acct_a, t2 unread on acct_b).
    let unreads = store
        .read_pool()
        .read("test_multi_unreads", query_account_unread_counts_sync)
        .await
        .expect("unreads");
    assert_eq!(unreads.len(), 2);
    assert_eq!(unreads[0].account_id, acct_a);
    assert_eq!(unreads[0].unread_threads, 1);
    assert_eq!(unreads[1].account_id, acct_b);
    assert_eq!(unreads[1].unread_threads, 1);

    // Verify AccountSummary::initial_sync_completed decodes both 0 and 1 from SQLite.
    let acct_b_str = acct_b.as_str().to_owned();
    store
        .write_immediate("clear_initial_sync_b", move |conn| {
            conn.execute(
                "UPDATE accounts SET initial_sync_completed = 0 WHERE account_id = ?1",
                params![acct_b_str],
            )?;
            Ok(())
        })
        .await
        .expect("update initial_sync_completed");
    let snap = store.load_snapshot().await.expect("load snapshot");
    let sum_a = snap
        .accounts
        .iter()
        .find(|a| a.account_id == acct_a)
        .expect("acct_a summary");
    let sum_b = snap
        .accounts
        .iter()
        .find(|a| a.account_id == acct_b)
        .expect("acct_b summary");
    assert!(sum_a.initial_sync_completed);
    assert!(!sum_b.initial_sync_completed);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn non_disposal_and_disposal_views_isolate_aggregates_and_unread_counts() {
    let (root, paths) = temp_paths("mailbox-disposal-isolation");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let tid_draft = ThreadId::new_v7();
    let acct_s = acct.as_str().to_owned();
    let tid_s = tid.as_str().to_owned();
    let tid_draft_s = tid_draft.as_str().to_owned();

    store
        .write_immediate("seed_mixed_thread", move |conn| {
            insert_named_account(conn, &acct_s, "Main", 100)?;
            insert_thread(conn, &tid_s, &acct_s, 2_000)?;
            insert_thread(conn, &tid_draft_s, &acct_s, 2_500)?;

            // 1 Inbox msg (read)
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_s,
                StandardFolder::Inbox,
                "Alice",
                "alice@example.test",
                "Project Plan",
                "Initial plan",
                "2026-12-01T10:00:00Z",
                1_000,
                false,
                false,
                false,
            )?;
            // 1 inline Sent reply (read, newer than Inbox)
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_s,
                StandardFolder::Sent,
                "Me",
                "me@example.test",
                "Re: Project Plan",
                "Looks good",
                "2026-12-01T11:00:00Z",
                2_000,
                false,
                false,
                false,
            )?;
            // 1 Trash msg (unread, starred, newer)
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_s,
                StandardFolder::Trash,
                "Spammy",
                "spam@example.test",
                "Trashed reply",
                "Should not leak into Inbox",
                "2026-12-01T12:00:00Z",
                3_000,
                true,
                true,
                true,
            )?;
            // 1 Junk msg on the same thread (unread, starred, newest)
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_s,
                StandardFolder::Junk,
                "Junk Sender",
                "junk@example.test",
                "Junk reply",
                "Junk should not leak",
                "2026-12-01T13:00:00Z",
                4_000,
                true,
                true,
                false,
            )?;
            // Separate thread with 1 Sent + 1 Drafts msg to verify Drafts isolation
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_draft_s,
                StandardFolder::Sent,
                "Me",
                "me@example.test",
                "Draft thread",
                "Sent part",
                "2026-12-01T10:30:00Z",
                1_500,
                false,
                false,
                false,
            )?;
            insert_message(
                conn,
                MessageId::new_v7().as_str(),
                &acct_s,
                &tid_draft_s,
                StandardFolder::Drafts,
                "Me",
                "me@example.test",
                "Draft thread",
                "Unsent draft body",
                "2026-12-01T11:30:00Z",
                2_500,
                false,
                false,
                false,
            )?;
            Ok(())
        })
        .await
        .expect("seed");

    let acct_for_inbox = acct.clone();
    let inbox_page = store
        .read_pool()
        .read("query_inbox", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::Account(acct_for_inbox),
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("inbox");

    assert_eq!(inbox_page.total_count, 1);
    let inbox_row = &inbox_page.rows[0];
    assert_eq!(inbox_row.message_count, 2);
    assert!(!inbox_row.is_unread);
    assert!(!inbox_row.is_starred);
    assert!(!inbox_row.has_attachments);
    assert_eq!(inbox_row.latest_message_at_ms, 2_000);
    assert_eq!(inbox_row.snippet, "Looks good");

    let acct_for_trash = acct.clone();
    let trash_page = store
        .read_pool()
        .read("query_trash", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::Account(acct_for_trash),
                    folder: StandardFolder::Trash,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("trash");

    assert_eq!(trash_page.total_count, 1);
    let trash_row = &trash_page.rows[0];
    assert_eq!(trash_row.message_count, 1);
    assert!(trash_row.is_unread);
    assert!(trash_row.is_starred);
    assert!(trash_row.has_attachments);
    assert_eq!(trash_row.latest_message_at_ms, 3_000);
    assert_eq!(trash_row.snippet, "Should not leak into Inbox");

    let acct_for_junk = acct.clone();
    let junk_page = store
        .read_pool()
        .read("query_junk", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::Account(acct_for_junk),
                    folder: StandardFolder::Junk,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("junk");

    assert_eq!(junk_page.total_count, 1);
    let junk_row = &junk_page.rows[0];
    assert_eq!(junk_row.message_count, 1);
    assert!(junk_row.is_unread);
    assert!(junk_row.is_starred);
    assert!(!junk_row.has_attachments);
    assert_eq!(junk_row.latest_message_at_ms, 4_000);
    assert_eq!(junk_row.snippet, "Junk should not leak");

    let acct_for_drafts = acct.clone();
    let drafts_page = store
        .read_pool()
        .read("query_drafts", move |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::Account(acct_for_drafts),
                    folder: StandardFolder::Drafts,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 50,
                },
            )
        })
        .await
        .expect("drafts");

    assert_eq!(drafts_page.total_count, 1);
    let drafts_row = &drafts_page.rows[0];
    assert_eq!(drafts_row.message_count, 1);
    assert_eq!(drafts_row.latest_message_at_ms, 2_500);
    assert_eq!(drafts_row.snippet, "Unsent draft body");

    // Folder counts & account unread counts (Trash & Junk unread must NOT inflate Inbox unread).
    let counts = store
        .read_pool()
        .read("folder_counts", |conn| {
            query_folder_counts_sync(conn, &MailboxScope::AllMailboxes)
        })
        .await
        .expect("folder counts");
    assert_eq!(counts.inbox, 1);
    assert_eq!(counts.sent, 2);
    assert_eq!(counts.trash, 1);
    assert_eq!(counts.drafts, 1);
    assert_eq!(counts.archive, 0);
    assert_eq!(counts.junk, 1);

    let unreads = store
        .read_pool()
        .read("account_unreads", query_account_unread_counts_sync)
        .await
        .expect("account unreads");
    assert_eq!(unreads.len(), 1);
    assert_eq!(unreads[0].account_id, acct);
    assert_eq!(unreads[0].unread_threads, 0);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn virtualized_10000_threads_slice_is_accurate_clamped_and_fast() {
    let (root, paths) = temp_paths("mailbox-10k-virtual");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct = AccountId::new_v7();
    let acct_s = acct.as_str().to_owned();

    store
        .write_immediate("seed_10k_threads", move |conn| {
            insert_named_account(conn, &acct_s, "Bulk", 100)?;
            let mut t_stmt = conn.prepare(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, 'Preview', '2026-12-01T10:00:00Z', ?4, 0, 0, 1, ?4, ?4)",
            )?;
            let mut m_stmt = conn.prepare(
                "INSERT INTO messages (
                    message_id, account_id, thread_id, standard_folder,
                    from_name, from_address, subject, snippet,
                    received_at, received_at_ms, size_bytes,
                    is_unread, is_starred, has_attachments, body_state,
                    created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, 'inbox', 'Sender', 's@example.test', ?4, 'Preview',
                          '2026-12-01T10:00:00Z', ?5, 256, 0, 0, 0, 'Cached', ?5, ?5)",
            )?;

            for i in 0..10_000_i64 {
                let tid = format!("01937c00-0000-7000-8000-{i:012}");
                let mid = format!("01937c00-0001-7000-8000-{i:012}");
                let subj = format!("Subject #{i}");
                let ts = 1_700_000_000_000 + i * 1_000;
                t_stmt.execute(params![tid, acct_s, subj, ts])?;
                m_stmt.execute(params![mid, acct_s, tid, subj, ts])?;
            }
            Ok(())
        })
        .await
        .expect("seed 10k");

    // Slice around y = 320_000px (stride 77px -> offset ~4155, limit 30).
    let start = Instant::now();
    let page = store
        .read_pool()
        .read("slice_10k", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 4_155,
                    limit: 30,
                },
            )
        })
        .await
        .expect("slice 10k");
    let elapsed = start.elapsed();

    assert_eq!(page.total_count, 10_000);
    assert_eq!(page.offset, 4_155);
    assert_eq!(page.rows.len(), 30);
    // Newest is i = 9999 (index 0), so offset 4155 corresponds to i = 9999 - 4155 = 5844.
    assert_eq!(page.rows[0].subject, "Subject #5844");
    assert_eq!(page.rows[29].subject, "Subject #5815");
    assert!(
        elapsed.as_millis() < 500,
        "10k ReadPool slice unexpectedly slow: {elapsed:?}"
    );

    // Offset beyond total_count clamps cleanly to the tail window.
    let clamped = store
        .read_pool()
        .read("slice_clamped", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 12_000,
                    limit: 25,
                },
            )
        })
        .await
        .expect("clamped");
    assert_eq!(clamped.total_count, 10_000);
    assert_eq!(clamped.offset, 9_975);
    assert_eq!(clamped.rows.len(), 25);
    assert_eq!(clamped.rows[0].subject, "Subject #24");
    assert_eq!(clamped.rows[24].subject, "Subject #0");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
