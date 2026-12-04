//! Unit and integration tests for Story 2.3 schema v3 (`pending_ops`), scoped thread triage,
//! inline `Sent` preservation, `ExpungeFromTrash` durability + blob cleanup, and sync overwrite protection.

use std::sync::Arc;

use rusqlite::{Connection as SyncConnection, params};

use super::{insert_test_account, temp_paths};
use crate::credentials::{InMemoryCredentialStore, SecretString};
use crate::domain::{
    AccountId, AddAccountRequest, MailboxScope, MessageId, ProviderKind, StandardFolder, ThreadId,
    ThreadListQuery, ThreadTriageAction, TlsMode, TriageOutcome,
};
use crate::error::CoreError;
use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use crate::service::{CoreHandle, RefreshSignal};
use crate::store::{
    LATEST_SCHEMA_VERSION, MIGRATION_0001_INIT, MIGRATION_0002_MAILBOX_SYNC, SqliteStore,
    query_thread_list_page_sync,
};
use crate::sync::ingest::{BodyState, ParsedMessage};

struct SeedMsg {
    message_id: MessageId,
    folder: StandardFolder,
    remote_folder: &'static str,
    uidvalidity: u32,
    uid: u32,
    rfc_message_id: &'static str,
    received_at_ms: i64,
    is_unread: bool,
    is_starred: bool,
}

fn seed_thread_and_messages(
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
struct PendingOpRow {
    op_seq: i64,
    account_id: String,
    message_id: Option<String>,
    source_remote_folder: Option<String>,
    expected_uidvalidity: Option<i64>,
    source_uid: Option<i64>,
    rfc_message_id: Option<String>,
    op_type: String,
    payload: String,
}

async fn list_pending_ops(store: &SqliteStore) -> Vec<PendingOpRow> {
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

#[tokio::test]
async fn expunge_from_trash_keeps_durable_pending_ops_protects_sync_and_cascades_on_account_delete() {
    let (root, paths) = temp_paths("triage-expunge-durability");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid_mixed = ThreadId::new_v7();
    let tid_trash_only = ThreadId::new_v7();
    let inbox_msg = MessageId::new_v7();
    let trash_msg_mixed = MessageId::new_v7();
    let trash_msg_solo = MessageId::new_v7();

    // Write blobs for both inbox_msg and trash_msg_mixed to test purge_message_blobs.
    let inbox_blob = paths
        .write_blob_atomic(&acct_id, &inbox_msg, "blob-keep", b"keep")
        .expect("write keep blob");
    let trash_blob = paths
        .write_blob_atomic(&acct_id, &trash_msg_mixed, "blob-del", b"delete-me")
        .expect("write del blob");

    let a = acct_id.clone();
    let tm1 = tid_mixed.clone();
    let tm2 = tid_trash_only.clone();
    let im = inbox_msg.clone();
    let tmm = trash_msg_mixed.clone();
    let tms = trash_msg_solo.clone();
    store
        .write_immediate("seed", move |conn| {
            insert_test_account(conn, a.as_str())?;
            seed_thread_and_messages(
                conn,
                &a,
                &tm1,
                &[
                    SeedMsg {
                        message_id: im,
                        folder: StandardFolder::Inbox,
                        remote_folder: "INBOX",
                        uidvalidity: 50,
                        uid: 501,
                        rfc_message_id: "<keep-501@example.test>",
                        received_at_ms: 1000,
                        is_unread: true,
                        is_starred: false,
                    },
                    SeedMsg {
                        message_id: tmm,
                        folder: StandardFolder::Trash,
                        remote_folder: "Trash",
                        uidvalidity: 60,
                        uid: 601,
                        rfc_message_id: "<del-601@example.test>",
                        received_at_ms: 2000,
                        is_unread: false,
                        is_starred: false,
                    },
                ],
            )?;
            seed_thread_and_messages(
                conn,
                &a,
                &tm2,
                &[SeedMsg {
                    message_id: tms,
                    folder: StandardFolder::Trash,
                    remote_folder: "Trash",
                    uidvalidity: 60,
                    uid: 602,
                    rfc_message_id: "<del-602@example.test>",
                    received_at_ms: 3000,
                    is_unread: false,
                    is_starred: false,
                }],
            )
        })
        .await
        .expect("seed");

    // 1. Mark inbox_msg read -> pending_ops row must protect it from sync flag overwrite!
    store
        .apply_thread_triage(
            &acct_id,
            &tid_mixed,
            StandardFolder::Inbox,
            ThreadTriageAction::SetRead(true),
        )
        .await
        .expect("set read");

    let reingest = ParsedMessage {
        message_id: MessageId::new_v7(),
        standard_folder: StandardFolder::Inbox,
        remote_folder_name: String::from("INBOX"),
        uidvalidity: 50,
        uid: 501,
        rfc_message_id: Some(String::from("<keep-501@example.test>")),
        in_reply_to: None,
        references: vec![],
        from_name: String::from("Alice"),
        from_address: String::from("alice@example.test"),
        to_addresses: vec![],
        cc_addresses: vec![],
        delivered_to: None,
        reply_to: None,
        subject: String::from("Test Subject"),
        snippet: String::from("Preview snippet"),
        received_at: String::from("2026-12-01T10:00:00Z"),
        received_at_ms: 1000,
        size_bytes: 256,
        is_unread: true,
        is_starred: true,
        has_attachments: false,
        body_state: BodyState::Cached,
        bodystructure_json: None,
        raw_html: None,
        raw_plain: None,
        attachments: vec![],
    };
    store
        .ingest_parsed_messages(&acct_id, vec![reingest])
        .await
        .expect("reingest");

    let protected_unread: i64 = store
        .read_pool()
        .read("check_protected", {
            let id = inbox_msg.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT is_unread FROM messages WHERE message_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("check protected");
    assert_eq!(
        protected_unread, 0,
        "pending_ops must protect message flags from sync overwrite"
    );

    // 2. ExpungeFromTrash on mixed thread deletes ONLY trash_msg_mixed, preserves inbox_msg,
    //    and keeps durable pending_ops row with message_id = NULL + remote coordinates intact.
    let (exp_mixed, exp_ids) = store
        .apply_thread_triage(
            &acct_id,
            &tid_mixed,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge mixed");
    assert_eq!(
        exp_mixed,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );
    assert_eq!(exp_ids, vec![trash_msg_mixed.clone()]);

    for msg_id in &exp_ids {
        paths
            .purge_message_blobs(&acct_id, msg_id)
            .expect("purge expunged blobs");
    }
    assert!(!trash_blob.exists(), "expunged message blob must be deleted");
    assert!(inbox_blob.exists(), "surviving message blob must remain");

    // 3. ExpungeFromTrash on trash-only thread prunes the empty thread row too.
    let (exp_solo, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid_trash_only,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge solo");
    assert_eq!(exp_solo.affected_messages, 1);

    let solo_thread_exists: i64 = store
        .read_pool()
        .read("solo_thread_gone", {
            let tid_s = tid_trash_only.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM threads WHERE thread_id = ?1",
                    params![tid_s],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("solo thread gone");
    assert_eq!(solo_thread_exists, 0);

    let ops = list_pending_ops(&store).await;
    assert_eq!(ops.len(), 3);
    assert_eq!(ops[1].op_type, "expunge");
    assert_eq!(ops[1].message_id, None, "ON DELETE SET NULL must preserve expunge row");
    assert_eq!(ops[1].source_remote_folder.as_deref(), Some("Trash"));
    assert_eq!(ops[1].expected_uidvalidity, Some(60));
    assert_eq!(ops[1].source_uid, Some(601));
    assert_eq!(ops[1].rfc_message_id.as_deref(), Some("<del-601@example.test>"));
    assert_eq!(ops[2].op_type, "expunge");
    assert_eq!(ops[2].source_uid, Some(602));

    // 4. Account deletion cascades and cleans all pending_ops rows.
    store.delete_account(&acct_id).await.expect("delete account");
    let ops_after_delete = list_pending_ops(&store).await;
    assert!(
        ops_after_delete.is_empty(),
        "ON DELETE CASCADE on account_id must wipe pending_ops"
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

struct DummyOkImap;
impl ImapBackend for DummyOkImap {
    fn verify_connection<'a>(&'a self, _params: &'a ConnectionParams) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

struct DummyOkSmtp;
impl SmtpBackend for DummyOkSmtp {
    fn verify_connection<'a>(&'a self, _params: &'a ConnectionParams) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn core_handle_triage_thread_emits_mailbox_updated_and_purges_expunged_blobs() {
    let (root, paths) = temp_paths("core-triage-handle");
    let creds = Arc::new(InMemoryCredentialStore::new());
    let core = CoreHandle::boot_with_ports(
        paths.clone(),
        creds,
        Arc::new(DummyOkImap),
        Arc::new(DummyOkSmtp),
    )
    .await
    .expect("boot core");

    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            from_email: String::from("work@example.test"),
            imap_host: String::from("imap.example.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("work@example.test"),
            imap_password: SecretString::new("secret"),
            smtp_host: String::from("smtp.example.test"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("work@example.test"),
            smtp_password: SecretString::new("secret"),
        })
        .await
        .expect("add account");

    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let blob_path = paths
        .write_blob_atomic(&acct.account_id, &mid, "expunge-blob", b"payload")
        .expect("write blob");

    // Seed a Trash message directly into the DB before calling CoreHandle::triage_thread.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open raw");
        seed_thread_and_messages(
            &conn,
            &acct.account_id,
            &tid,
            &[SeedMsg {
                message_id: mid.clone(),
                folder: StandardFolder::Trash,
                remote_folder: "Trash",
                uidvalidity: 99,
                uid: 991,
                rfc_message_id: "<trash-991@example.test>",
                received_at_ms: 5000,
                is_unread: false,
                is_starred: false,
            }],
        )
        .expect("seed trash msg");
    }

    let mut refresh_rx = core.subscribe_refresh();
    let outcome = core
        .triage_thread(
            &acct.account_id,
            &tid,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge via CoreHandle");

    assert_eq!(
        outcome,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );
    assert!(!blob_path.exists(), "CoreHandle must purge expunged blobs after commit");

    let sig = refresh_rx.try_recv().expect("MailboxUpdated signal");
    assert_eq!(sig, RefreshSignal::MailboxUpdated(acct.account_id.clone()));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
