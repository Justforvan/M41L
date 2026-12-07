//! Story 2.4 store tests: pending-op count/complete/cancel/prune, confirmed-move chained rewrite,
//! stale-epoch cancel + detach, and detach-not-delete UIDVALIDITY reset with ingest rebinding.

use rusqlite::{Connection as SyncConnection, params};

use super::{insert_test_account, temp_paths};
use crate::domain::{AccountId, MessageId, StandardFolder, ThreadId};
use crate::store::{ConfirmedMove, SqliteStore};
use crate::sync::ingest::{BodyState, RawImapMessage, parse_imap_message};

struct Seed {
    id: MessageId,
    folder: &'static str,
    remote: &'static str,
    uidvalidity: u32,
    uid: u32,
    rfc: Option<&'static str>,
}

fn seed(conn: &SyncConnection, acct: &AccountId, thread: &ThreadId, msgs: &[&Seed]) {
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 1, 0, ?3, 1000, 1000)",
        params![thread.as_str(), acct.as_str(), msgs.len() as i64],
    )
    .unwrap();
    for m in msgs {
        conn.execute(
            "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
                remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
                subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
                has_attachments, body_state, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'A', 'a@example.test', 'S', 'P', \
                '2026-12-01T10:00:00Z', 1000, 10, 1, 0, 0, 'Cached', 1000, 1000)",
            params![
                m.id.as_str(),
                acct.as_str(),
                thread.as_str(),
                m.folder,
                m.remote,
                m.uidvalidity,
                m.uid,
                m.rfc
            ],
        )
        .unwrap();
    }
}

fn insert_op(
    conn: &SyncConnection,
    acct: &AccountId,
    msg: &Seed,
    op_type: &str,
    coords: (Option<&str>, Option<u32>, Option<u32>),
) -> i64 {
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'true', 1000)",
        params![
            acct.as_str(),
            msg.id.as_str(),
            coords.0,
            coords.1,
            coords.2,
            msg.rfc,
            op_type
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn coords(
    conn: &SyncConnection,
    sql: &str,
    key: &str,
) -> (Option<String>, Option<u32>, Option<u32>) {
    conn.query_row(sql, params![key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
}

fn msg_coords(conn: &SyncConnection, id: &MessageId) -> (Option<String>, Option<u32>, Option<u32>) {
    coords(
        conn,
        "SELECT remote_folder_name, uidvalidity, uid FROM messages WHERE message_id = ?1",
        id.as_str(),
    )
}

fn op_coords(conn: &SyncConnection, op_seq: i64) -> (Option<String>, Option<u32>, Option<u32>) {
    coords(
        conn,
        "SELECT source_remote_folder, expected_uidvalidity, source_uid FROM pending_ops WHERE op_seq = ?1",
        &op_seq.to_string(),
    )
}

fn exists(conn: &SyncConnection, table: &str, column: &str, key: &str) -> bool {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
        params![key],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

async fn open_with_account(
    label: &str,
) -> (std::path::PathBuf, SqliteStore, AccountId, SyncConnection) {
    let (root, paths) = temp_paths(label);
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct = AccountId::new_v7();
    let conn = SyncConnection::open(paths.db_path()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    insert_test_account(&conn, acct.as_str()).unwrap();
    (root, store, acct, conn)
}

#[tokio::test]
async fn confirm_move_rewrites_chained_ops_and_handles_unresolved_destinations() {
    let (root, store, acct, conn) = open_with_account("replay-confirm").await;
    let thread = ThreadId::new_v7();
    let m1 = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 10,
        rfc: Some("r1@x"),
    };
    let m2 = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 11,
        rfc: None,
    };
    let m3 = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 12,
        rfc: Some("r3@x"),
    };
    seed(&conn, &acct, &thread, &[&m1, &m2, &m3]);
    let inbox = |uid| (Some("INBOX"), Some(1), Some(uid));
    let a = insert_op(&conn, &acct, &m1, "archive", inbox(10));
    let b = insert_op(&conn, &acct, &m1, "set_read", inbox(10));
    let c = insert_op(&conn, &acct, &m2, "archive", inbox(11));
    let _d = insert_op(&conn, &acct, &m2, "set_starred", inbox(11));
    let e = insert_op(&conn, &acct, &m3, "archive", inbox(12));
    assert_eq!(store.count_pending_ops(&acct).await.unwrap(), 5);

    let ops = store.load_pending_ops(&acct, 0, 2).await.unwrap();
    assert_eq!(ops.iter().map(|o| o.op_seq).collect::<Vec<_>>(), vec![a, b]);
    assert_eq!(ops[0].source_uid, Some(10));

    let dest = |uid| ConfirmedMove {
        dest_remote_folder: String::from("Archive"),
        dest_uidvalidity: 5,
        dest_uid: uid,
    };
    assert_eq!(
        store.confirm_move(&acct, a, dest(Some(77))).await.unwrap(),
        None
    );
    let archive77 = (Some(String::from("Archive")), Some(5), Some(77));
    assert_eq!(msg_coords(&conn, &m1.id), archive77);
    assert_eq!(
        op_coords(&conn, b),
        archive77,
        "later op inherits the destination UID"
    );

    let pruned = store.confirm_move(&acct, c, dest(None)).await.unwrap();
    assert_eq!(
        pruned,
        Some(m2.id.clone()),
        "unresolved row without rfc_message_id is deleted"
    );
    assert!(!exists(&conn, "messages", "message_id", m2.id.as_str()));
    assert!(!exists(&conn, "pending_ops", "message_id", m2.id.as_str()));

    assert_eq!(
        store.confirm_move(&acct, e, dest(None)).await.unwrap(),
        None
    );
    assert_eq!(
        msg_coords(&conn, &m3.id),
        (Some(String::from("Archive")), Some(5), None)
    );

    assert_eq!(store.count_pending_ops(&acct).await.unwrap(), 1);
    store.complete_pending_op(&acct, b).await.unwrap();
    assert_eq!(store.count_pending_ops(&acct).await.unwrap(), 0);

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cancel_revert_stale_epoch_detach_and_prune_are_scoped() {
    let (root, store, acct, conn) = open_with_account("replay-cancel").await;
    for (sf, remote) in [("inbox", "INBOX"), ("archive", "Archive")] {
        conn.execute(
            "INSERT INTO folder_mappings (account_id, standard_folder, remote_folder_name, source, \
                uidvalidity, last_synced_uid, updated_at_ms) VALUES (?1, ?2, ?3, 'special_use', 1, 1, 1)",
            params![acct.as_str(), sf, remote],
        )
        .unwrap();
    }
    let thread = ThreadId::new_v7();
    let moved = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 10,
        rfc: Some("m@x"),
    };
    let stale = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 11,
        rfc: Some("s@x"),
    };
    let fresh = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 2,
        uid: 4,
        rfc: Some("f@x"),
    };
    let other = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "Archive",
        uidvalidity: 5,
        uid: 3,
        rfc: Some("o@x"),
    };
    seed(&conn, &acct, &thread, &[&moved, &stale, &fresh, &other]);
    let mv = insert_op(
        &conn,
        &acct,
        &moved,
        "archive",
        (Some("INBOX"), Some(1), Some(10)),
    );
    insert_op(
        &conn,
        &acct,
        &stale,
        "set_read",
        (Some("INBOX"), Some(1), Some(11)),
    );
    let fresh_op = insert_op(
        &conn,
        &acct,
        &fresh,
        "set_read",
        (Some("INBOX"), Some(2), Some(4)),
    );
    let other_op = insert_op(
        &conn,
        &acct,
        &other,
        "set_starred",
        (Some("Archive"), Some(5), Some(3)),
    );

    assert!(
        store
            .cancel_pending_op_reverting_folder(&acct, mv)
            .await
            .unwrap()
    );
    let folder: String = conn
        .query_row(
            "SELECT standard_folder FROM messages WHERE message_id = ?1",
            params![moved.id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        folder, "inbox",
        "cancelled move reverts to the folder mapped to its source"
    );

    // Cancelling an earlier move must NOT revert standard_folder when a later move is still queued.
    let chained_thread = ThreadId::new_v7();
    let chained = Seed {
        id: MessageId::new_v7(),
        folder: "trash",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 12,
        rfc: Some("ch@x"),
    };
    seed(&conn, &acct, &chained_thread, &[&chained]);
    let mv1 = insert_op(
        &conn,
        &acct,
        &chained,
        "archive",
        (Some("INBOX"), Some(1), Some(12)),
    );
    let mv2 = insert_op(
        &conn,
        &acct,
        &chained,
        "move_to_trash",
        (Some("INBOX"), Some(1), Some(12)),
    );
    assert!(
        !store
            .cancel_pending_op_reverting_folder(&acct, mv1)
            .await
            .unwrap()
    );
    let chained_folder: String = conn
        .query_row(
            "SELECT standard_folder FROM messages WHERE message_id = ?1",
            params![chained.id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        chained_folder, "trash",
        "later queued move keeps optimistic destination folder"
    );
    store.complete_pending_op(&acct, mv2).await.unwrap();

    assert_eq!(
        store
            .cancel_stale_epoch_ops(&acct, "INBOX", 2)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        msg_coords(&conn, &stale.id),
        (Some(String::from("INBOX")), None, None),
        "stale row detached, kept"
    );
    assert_eq!(
        msg_coords(&conn, &fresh.id).2,
        Some(4),
        "current-epoch row untouched"
    );
    assert_eq!(
        op_coords(&conn, fresh_op).1,
        Some(2),
        "current-epoch op kept"
    );
    assert_eq!(
        op_coords(&conn, other_op).0.as_deref(),
        Some("Archive"),
        "other folder kept"
    );

    assert_eq!(
        store.prune_message_for_op(&acct, other_op).await.unwrap(),
        Some(other.id.clone())
    );
    assert!(!exists(&conn, "messages", "message_id", other.id.as_str()));
    assert_eq!(store.count_pending_ops(&acct).await.unwrap(), 1);

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn parsed(
    remote_uv: u32,
    uid: u32,
    rfc: Option<&str>,
    unread: bool,
    starred: bool,
) -> crate::sync::ingest::ParsedMessage {
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let mid = rfc
        .map(|r| format!("Message-ID: <{r}>\r\n"))
        .unwrap_or_default();
    let raw = format!("From: a@example.com\r\nSubject: Rebind\r\n{mid}\r\nBody\r\n");
    parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: remote_uv,
            uid,
            internal_date_ms: Some(now_ms),
            size_bytes: raw.len() as u64,
            is_unread: unread,
            is_starred: starred,
            bodystructure_json: None,
            raw_bytes: raw.into_bytes(),
            header_only: false,
        },
        now_ms,
    )
}

#[tokio::test]
async fn uidvalidity_reset_detaches_then_ingest_rebinds_with_pending_guard_and_purges_rest() {
    let (root, store, acct, conn) = open_with_account("replay-rebind").await;
    store
        .ingest_parsed_messages(
            &acct,
            vec![
                parsed(1, 10, Some("r1@x"), true, false),
                parsed(1, 11, Some("r2@x"), true, false),
                parsed(1, 12, Some("r3@x"), true, false),
                parsed(1, 13, None, true, false),
            ],
        )
        .await
        .unwrap();
    let id_of = |rfc: &str| -> String {
        conn.query_row(
            "SELECT message_id FROM messages WHERE rfc_message_id = ?1",
            params![rfc],
            |r| r.get(0),
        )
        .unwrap()
    };
    let (r1, r2, r3) = (id_of("r1@x"), id_of("r2@x"), id_of("r3@x"));

    // r2 has an undrained op (queued while detached) and optimistic local state.
    conn.execute(
        "UPDATE messages SET standard_folder = 'archive', is_starred = 1 WHERE message_id = ?1",
        params![r2],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'INBOX', NULL, NULL, 'r2@x', 'set_starred', 'true', 1000)",
        params![acct.as_str(), r2],
    )
    .unwrap();
    conn.execute(
        "UPDATE messages SET uid = NULL, uidvalidity = NULL WHERE message_id = ?1",
        params![r2],
    )
    .unwrap();

    let deleted = store
        .clear_folder_messages_for_uidvalidity_reset(&acct, "INBOX")
        .await
        .unwrap();
    assert_eq!(
        deleted.len(),
        1,
        "row without rfc_message_id is deleted, not detached"
    );
    let detached: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages WHERE uid IS NULL", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(detached, 3);

    let outcome = store
        .ingest_parsed_messages(
            &acct,
            vec![
                parsed(2, 1, Some("r1@x"), false, false),
                parsed(2, 2, Some("r2@x"), true, false),
            ],
        )
        .await
        .unwrap();
    assert_eq!((outcome.inserted, outcome.updated), (0, 2));
    assert!(
        outcome.rebound_pending_ops,
        "rebinding r2 with a queued pending_op must flag rebound_pending_ops"
    );

    let r1_row: (u32, u32, i64, String) = conn
        .query_row(
            "SELECT uidvalidity, uid, is_unread, standard_folder FROM messages WHERE message_id = ?1",
            params![r1],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        r1_row,
        (2, 1, 0, String::from("inbox")),
        "non-pending rebind refreshes flags"
    );

    let r2_row: (u32, u32, i64, String) = conn
        .query_row(
            "SELECT uidvalidity, uid, is_starred, standard_folder FROM messages WHERE message_id = ?1",
            params![r2],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        r2_row,
        (2, 2, 1, String::from("archive")),
        "pending guard keeps flags and folder"
    );
    let op: (Option<String>, Option<u32>, Option<u32>) = conn
        .query_row(
            "SELECT source_remote_folder, expected_uidvalidity, source_uid FROM pending_ops WHERE message_id = ?1",
            params![r2],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        op,
        (Some(String::from("INBOX")), Some(2), Some(2)),
        "queued op coordinates rebound"
    );

    let purged = store
        .purge_detached_folder_messages(&acct, "INBOX")
        .await
        .unwrap();
    assert_eq!(purged.len(), 1);
    assert_eq!(
        purged[0].as_str(),
        r3,
        "only the unmatched detached row is purged"
    );

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn detached_headers_only_rebind_upgrades_body_and_fts() {
    let (root, paths) = temp_paths("detached-upgrade");
    let store = SqliteStore::open(paths.clone()).await.unwrap();
    let conn = SyncConnection::open(paths.db_path()).unwrap();
    let acct = AccountId::new_v7();
    insert_test_account(&conn, acct.as_str()).unwrap();

    // Seed a detached HeadersOnly row with rfc_message_id = "hdr@x".
    let mut hdr_only = parsed(1, 50, Some("hdr@x"), true, false);
    hdr_only.body_state = BodyState::HeadersOnly;
    hdr_only.raw_plain = None;
    hdr_only.snippet = String::new();
    let msg_id = hdr_only.message_id.clone();
    store
        .ingest_parsed_messages(&acct, vec![hdr_only])
        .await
        .unwrap();
    conn.execute(
        "UPDATE messages SET uid = NULL, uidvalidity = NULL WHERE message_id = ?1",
        params![msg_id.as_str()],
    )
    .unwrap();

    // Rebind against a Cached ParsedMessage for the same rfc_message_id.
    let mut cached = parsed(2, 7, Some("hdr@x"), true, false);
    cached.body_state = BodyState::Cached;
    cached.raw_plain = Some(String::from("Detached body upgraded cleanly"));
    cached.snippet = String::from("Detached body upgraded cleanly");
    let outcome = store
        .ingest_parsed_messages(&acct, vec![cached])
        .await
        .unwrap();
    assert_eq!((outcome.inserted, outcome.updated), (0, 1));
    assert!(outcome.orphaned_parsed_ids.is_empty());

    let (body_state, snippet): (String, String) = conn
        .query_row(
            "SELECT body_state, snippet FROM messages WHERE message_id = ?1",
            params![msg_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(body_state, "Cached");
    assert_eq!(snippet, "Detached body upgraded cleanly");

    let raw_plain: String = conn
        .query_row(
            "SELECT raw_plain FROM message_bodies WHERE message_id = ?1",
            params![msg_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw_plain, "Detached body upgraded cleanly");

    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH '\"upgraded\"' AND message_id = ?1",
            params![msg_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_hits, 1);

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}
