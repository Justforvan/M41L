//! Unit and integration tests for Story 2.3 schema v3 (`pending_ops`), scoped thread triage,
//! inline `Sent` preservation, `ExpungeFromTrash` durability + blob cleanup, and sync overwrite protection.

use rusqlite::{Connection as SyncConnection, params};

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, MailboxScope, MessageId, StandardFolder, ThreadId, ThreadListQuery,
    ThreadTriageAction, TriageOutcome,
};
use crate::error::CoreError;
use crate::store::{
    LATEST_SCHEMA_VERSION, MIGRATION_0001_INIT, MIGRATION_0002_MAILBOX_SYNC, SqliteStore,
    query_thread_list_page_sync,
};

pub(super) struct SeedMsg {
    pub(super) message_id: MessageId,
    pub(super) folder: StandardFolder,
    pub(super) remote_folder: &'static str,
    pub(super) uidvalidity: u32,
    pub(super) uid: u32,
    pub(super) rfc_message_id: &'static str,
    pub(super) received_at_ms: i64,
    pub(super) is_unread: bool,
    pub(super) is_starred: bool,
}

pub(super) fn seed_thread_and_messages(
    conn: &SyncConnection,
    account_id: &AccountId,
    thread_id: &ThreadId,
    messages: &[SeedMsg],
) -> rusqlite::Result<()> {
    let latest_ms = messages
        .iter()
        .map(|m| m.received_at_ms)
        .max()
        .unwrap_or(1000);
    conn.execute(
        "INSERT INTO threads (
            thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, 'Test Subject', 'Preview snippet', '2026-12-01T10:00:00Z', ?3, 1, 0, ?4, 1000, 1000)",
        params![
            thread_id.as_str(),
            account_id.as_str(),
            latest_ms,
            messages.len() as i64
        ],
    )?;

    for m in messages {
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                remote_folder_name, uidvalidity, uid, rfc_message_id,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state,
                created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8,
                'Alice', 'alice@example.test', 'Test Subject', 'Preview snippet',
                '2026-12-01T10:00:00Z', ?9, 256,
                ?10, ?11, 0, 'Cached',
                1000, 1000
             )",
            params![
                m.message_id.as_str(),
                account_id.as_str(),
                thread_id.as_str(),
                m.folder.as_db_str(),
                m.remote_folder,
                i64::from(m.uidvalidity),
                i64::from(m.uid),
                m.rfc_message_id,
                m.received_at_ms,
                i64::from(m.is_unread),
                i64::from(m.is_starred),
            ],
        )?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PendingOpRow {
    pub(super) op_seq: i64,
    pub(super) account_id: String,
    pub(super) message_id: Option<String>,
    pub(super) source_remote_folder: Option<String>,
    pub(super) expected_uidvalidity: Option<i64>,
    pub(super) source_uid: Option<i64>,
    pub(super) rfc_message_id: Option<String>,
    pub(super) op_type: String,
    pub(super) payload: String,
}

pub(super) async fn list_pending_ops(store: &SqliteStore) -> Vec<PendingOpRow> {
    store
        .read_pool()
        .read("list_pending_ops", |conn| {
            let mut stmt = conn.prepare(
                "SELECT op_seq, account_id, message_id, source_remote_folder, \
                        expected_uidvalidity, source_uid, rfc_message_id, op_type, payload \
                 FROM pending_ops ORDER BY op_seq ASC",
            )?;
            stmt.query_map([], |row| {
                Ok(PendingOpRow {
                    op_seq: row.get(0)?,
                    account_id: row.get(1)?,
                    message_id: row.get(2)?,
                    source_remote_folder: row.get(3)?,
                    expected_uidvalidity: row.get(4)?,
                    source_uid: row.get(5)?,
                    rfc_message_id: row.get(6)?,
                    op_type: row.get(7)?,
                    payload: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .expect("read pending_ops")
}

#[tokio::test]
async fn migration_v2_to_v3_creates_backup_and_pending_ops_table() {
    let (root, paths) = temp_paths("mig-v2-v3");
    paths.ensure_protected_dirs().expect("dirs");

    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v2 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("fk on");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch("PRAGMA user_version = 2;")
            .expect("set v2");
        insert_test_account(&conn, acct_id.as_str()).expect("seed acct");
        seed_thread_and_messages(
            &conn,
            &acct_id,
            &tid,
            &[SeedMsg {
                message_id: mid.clone(),
                folder: StandardFolder::Inbox,
                remote_folder: "INBOX",
                uidvalidity: 42,
                uid: 7,
                rfc_message_id: "<v2-msg@example.test>",
                received_at_ms: 2000,
                is_unread: true,
                is_starred: false,
            }],
        )
        .expect("seed msg");
    }

    let store = SqliteStore::open(paths.clone()).await.expect("migrate v3");
    assert!(
        paths.db_backup_path().exists(),
        "pre-migration v2 backup must exist"
    );

    let (user_version, msg_count): (u32, i64) = store
        .read_pool()
        .read("verify_v3", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            let _: i64 = conn.query_row("SELECT COUNT(*) FROM pending_ops", [], |r| r.get(0))?;
            Ok((ver, cnt))
        })
        .await
        .expect("verify v3");

    assert_eq!(user_version, LATEST_SCHEMA_VERSION);
    assert_eq!(msg_count, 1);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn archive_and_move_to_trash_preserve_inline_sent_replies_and_validate_folders() {
    let (root, paths) = temp_paths("triage-archive-trash");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let inbox_msg = MessageId::new_v7();
    let sent_msg = MessageId::new_v7();

    let a_clone = acct_id.clone();
    let t_clone = tid.clone();
    let im_clone = inbox_msg.clone();
    let sm_clone = sent_msg.clone();
    store
        .write_immediate("seed", move |conn| {
            insert_test_account(conn, a_clone.as_str())?;
            seed_thread_and_messages(
                conn,
                &a_clone,
                &t_clone,
                &[
                    SeedMsg {
                        message_id: im_clone,
                        folder: StandardFolder::Inbox,
                        remote_folder: "INBOX",
                        uidvalidity: 100,
                        uid: 10,
                        rfc_message_id: "<in-10@example.test>",
                        received_at_ms: 1000,
                        is_unread: true,
                        is_starred: false,
                    },
                    SeedMsg {
                        message_id: sm_clone,
                        folder: StandardFolder::Sent,
                        remote_folder: "Sent",
                        uidvalidity: 200,
                        uid: 20,
                        rfc_message_id: "<sent-20@example.test>",
                        received_at_ms: 2000,
                        is_unread: false,
                        is_starred: false,
                    },
                ],
            )
        })
        .await
        .expect("seed");

    // ArchiveThreadInboxOnly: only Inbox msg moves to archive; Sent stays in sent.
    let (outcome, expunged) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Inbox,
            ThreadTriageAction::ArchiveThreadInboxOnly,
        )
        .await
        .expect("archive");
    assert_eq!(
        outcome,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );
    assert!(expunged.is_empty());

    // Thread disappears from Inbox and appears in Archive.
    let inbox_page = store
        .read_pool()
        .read("inbox_page", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Inbox,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("inbox page");
    assert_eq!(inbox_page.total_count, 0);

    let archive_page = store
        .read_pool()
        .read("archive_page", |conn| {
            query_thread_list_page_sync(
                conn,
                &ThreadListQuery {
                    scope: MailboxScope::AllMailboxes,
                    folder: StandardFolder::Archive,
                    unread_only: false,
                    starred_only: false,
                    search_query: None,
                    offset: 0,
                    limit: 10,
                },
            )
        })
        .await
        .expect("archive page");
    assert_eq!(archive_page.total_count, 1);

    let ops = list_pending_ops(&store).await;
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].op_type, "archive");
    assert_eq!(ops[0].source_uid, Some(10));
    assert_eq!(ops[0].message_id.as_deref(), Some(inbox_msg.as_str()));

    // No-op if thread has no Inbox messages left.
    let (noop, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Inbox,
            ThreadTriageAction::ArchiveThreadInboxOnly,
        )
        .await
        .expect("noop archive");
    assert_eq!(noop, TriageOutcome::default());

    // MoveToTrash from Archive moves ONLY Archive msg to trash; Sent stays in sent.
    let (trash_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Archive,
            ThreadTriageAction::MoveToTrash,
        )
        .await
        .expect("move to trash");
    assert_eq!(
        trash_out,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );

    let sent_folder: String = store
        .read_pool()
        .read("check_sent", {
            let sid = sent_msg.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT standard_folder FROM messages WHERE message_id = ?1",
                    params![sid],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("check sent");
    assert_eq!(sent_folder, "sent");

    // Validation guards: MoveToTrash in Trash, Archive outside Inbox, Drafts triage.
    assert!(matches!(
        store
            .apply_thread_triage(
                &acct_id,
                &tid,
                StandardFolder::Trash,
                ThreadTriageAction::MoveToTrash,
            )
            .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        store
            .apply_thread_triage(
                &acct_id,
                &tid,
                StandardFolder::Archive,
                ThreadTriageAction::ArchiveThreadInboxOnly,
            )
            .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        store
            .apply_thread_triage(
                &acct_id,
                &tid,
                StandardFolder::Drafts,
                ThreadTriageAction::SetRead(true),
            )
            .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        store
            .apply_thread_triage(
                &acct_id,
                &tid,
                StandardFolder::Inbox,
                ThreadTriageAction::ExpungeFromTrash,
            )
            .await,
        Err(CoreError::Validation(_))
    ));

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mark_not_junk_and_set_read_starred_respect_visibility_and_idempotency() {
    let (root, paths) = temp_paths("triage-junk-flags");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();
    let inbox_msg = MessageId::new_v7();
    let sent_msg = MessageId::new_v7();
    let junk_msg = MessageId::new_v7();
    let trash_msg = MessageId::new_v7();

    let a = acct_id.clone();
    let t = tid.clone();
    let im = inbox_msg.clone();
    let sm = sent_msg.clone();
    let jm = junk_msg.clone();
    let tm = trash_msg.clone();
    store
        .write_immediate("seed", move |conn| {
            insert_test_account(conn, a.as_str())?;
            seed_thread_and_messages(
                conn,
                &a,
                &t,
                &[
                    SeedMsg {
                        message_id: im,
                        folder: StandardFolder::Inbox,
                        remote_folder: "INBOX",
                        uidvalidity: 1,
                        uid: 1,
                        rfc_message_id: "<m1@example.test>",
                        received_at_ms: 1000,
                        is_unread: true,
                        is_starred: true,
                    },
                    SeedMsg {
                        message_id: sm,
                        folder: StandardFolder::Sent,
                        remote_folder: "Sent",
                        uidvalidity: 2,
                        uid: 2,
                        rfc_message_id: "<m2@example.test>",
                        received_at_ms: 2000,
                        is_unread: true,
                        is_starred: true,
                    },
                    SeedMsg {
                        message_id: jm,
                        folder: StandardFolder::Junk,
                        remote_folder: "Junk",
                        uidvalidity: 3,
                        uid: 3,
                        rfc_message_id: "<m3@example.test>",
                        received_at_ms: 3000,
                        is_unread: true,
                        is_starred: false,
                    },
                    SeedMsg {
                        message_id: tm,
                        folder: StandardFolder::Trash,
                        remote_folder: "Trash",
                        uidvalidity: 4,
                        uid: 4,
                        rfc_message_id: "<m4@example.test>",
                        received_at_ms: 4000,
                        is_unread: true,
                        is_starred: true,
                    },
                ],
            )
        })
        .await
        .expect("seed");

    // SetRead(true) from Inbox updates Inbox + Sent, leaves Junk & Trash untouched.
    let (read_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Inbox,
            ThreadTriageAction::SetRead(true),
        )
        .await
        .expect("set read");
    assert_eq!(
        read_out,
        TriageOutcome {
            affected_messages: 2,
            enqueued_ops: 2,
        }
    );

    // Repeating SetRead(true) is idempotent (0 affected, 0 ops).
    let (read_again, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Inbox,
            ThreadTriageAction::SetRead(true),
        )
        .await
        .expect("set read idempotent");
    assert_eq!(read_again, TriageOutcome::default());

    // SetStarred(false) from Inbox clears starred on Inbox + Sent, leaves Trash starred!
    let (unstar_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Inbox,
            ThreadTriageAction::SetStarred(false),
        )
        .await
        .expect("unstar");
    assert_eq!(
        unstar_out,
        TriageOutcome {
            affected_messages: 2,
            enqueued_ops: 2,
        }
    );

    let trash_flags: (i64, i64) = store
        .read_pool()
        .read("trash_flags", {
            let tm_str = trash_msg.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
                    params![tm_str],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            }
        })
        .await
        .expect("trash flags");
    assert_eq!(trash_flags, (1, 1), "Trash message must remain untouched");

    // Disposal-folder scoping: SetRead(true) & SetStarred(false) from Trash update ONLY Trash msg,
    // leaving non-disposal Inbox + Sent messages untouched.
    let (trash_read_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Trash,
            ThreadTriageAction::SetRead(true),
        )
        .await
        .expect("trash set read");
    let (trash_unstar_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Trash,
            ThreadTriageAction::SetStarred(false),
        )
        .await
        .expect("trash unstar");
    assert_eq!(trash_read_out.affected_messages, 1);
    assert_eq!(trash_unstar_out.affected_messages, 1);

    let (trash_after, inbox_after): ((i64, i64), (i64, i64)) = store
        .read_pool()
        .read("check_disposal_scoping", {
            let tm_str = trash_msg.as_str().to_owned();
            let im_str = inbox_msg.as_str().to_owned();
            move |conn| {
                let t = conn.query_row(
                    "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
                    params![tm_str],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let i = conn.query_row(
                    "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
                    params![im_str],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Ok((t, i))
            }
        })
        .await
        .expect("check disposal scoping");
    assert_eq!(trash_after, (0, 0), "Trash msg updated by Trash triage");
    assert_eq!(inbox_after, (0, 0), "Inbox msg remains untouched");

    // MarkNotJunk outside Junk fails validation.
    assert!(matches!(
        store
            .apply_thread_triage(
                &acct_id,
                &tid,
                StandardFolder::Inbox,
                ThreadTriageAction::MarkNotJunk,
            )
            .await,
        Err(CoreError::Validation(_))
    ));

    // MarkNotJunk inside Junk moves ONLY Junk msg to inbox.
    let (not_junk_out, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Junk,
            ThreadTriageAction::MarkNotJunk,
        )
        .await
        .expect("mark not junk");
    assert_eq!(
        not_junk_out,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );

    let junk_now: String = store
        .read_pool()
        .read("check_junk_moved", {
            let jm_str = junk_msg.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT standard_folder FROM messages WHERE message_id = ?1",
                    params![jm_str],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("check junk");
    assert_eq!(junk_now, "inbox");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
