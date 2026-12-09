//! Story 2.4 store tests: pending-op count/complete/cancel/prune, confirmed-move chained rewrite,
//! stale-epoch cancel + detach, and detach-not-delete UIDVALIDITY reset with ingest rebinding.

use rusqlite::{Connection as SyncConnection, params};

use super::{insert_test_account, temp_paths};
use crate::domain::{AccountId, MessageId, StandardFolder, ThreadId};
use crate::store::{ConfirmMoveOutcome, ConfirmedMove, SqliteStore, ThreadMergeRecord};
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
        existing_dest_uid: None,
        prune_if_unmatched: false,
    };
    assert_eq!(
        store.confirm_move(&acct, a, dest(Some(77))).await.unwrap(),
        ConfirmMoveOutcome {
            resolved: true,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    let archive77 = (Some(String::from("Archive")), Some(5), Some(77));
    assert_eq!(msg_coords(&conn, &m1.id), archive77);
    assert_eq!(
        op_coords(&conn, b),
        archive77,
        "later op inherits the destination UID"
    );

    let outcome_c = store.confirm_move(&acct, c, dest(None)).await.unwrap();
    assert_eq!(
        outcome_c,
        ConfirmMoveOutcome {
            resolved: false,
            pruned: Some(m2.id.clone()),
            rebound_earlier_ops: false,
            merged_thread: None,
        },
        "unresolved row without rfc_message_id is deleted"
    );
    assert!(!exists(&conn, "messages", "message_id", m2.id.as_str()));
    assert!(!exists(&conn, "pending_ops", "message_id", m2.id.as_str()));

    assert_eq!(
        store.confirm_move(&acct, e, dest(None)).await.unwrap(),
        ConfirmMoveOutcome {
            resolved: false,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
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

    // Detached (`source_uid IS NULL`) ops carrying a stale `expected_uidvalidity` must survive
    // `cancel_stale_epoch_ops` so they can still rebind or resolve by `rfc_message_id`.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, NULL, 'detached-stale@x', 'expunge', '', 1005)",
        params![acct.as_str()],
    )
    .unwrap();
    let detached_stale_op = conn.last_insert_rowid();

    assert_eq!(
        store
            .cancel_stale_epoch_ops(&acct, "INBOX", 2)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        op_coords(&conn, detached_stale_op),
        (Some(String::from("INBOX")), Some(1), None),
        "detached source_uid IS NULL op must not be deleted by cancel_stale_epoch_ops"
    );
    store
        .complete_pending_op(&acct, detached_stale_op)
        .await
        .unwrap();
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

#[tokio::test]
async fn confirm_move_collapse_handles_unconfounded_flags_chained_moves_attachments_and_cross_thread_drafts()
 {
    let (root, store, acct, conn) = open_with_account("replay-collapse-matrix").await;

    // Case 1a (VG-4 unconfounded flag sync): both m1 & m2 start (is_unread=1, is_starred=0),
    // chained set_read("true") + duplicate set_starred("true") yield (0, 1) strictly from ops.
    let t1 = ThreadId::new_v7();
    let m1a = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 10,
        rfc: Some("Case1@Gmail.COM"),
    };
    let m2a = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 50,
        rfc: Some("case1@gmail.com"),
    };
    seed(&conn, &acct, &t1, &[&m1a, &m2a]);
    let op_move_1a = insert_op(
        &conn,
        &acct,
        &m1a,
        "archive",
        (Some("INBOX"), Some(1), Some(10)),
    );
    let op_read_1a = insert_op(
        &conn,
        &acct,
        &m1a,
        "set_read",
        (Some("INBOX"), Some(1), Some(10)),
    );
    let op_star_m1 = insert_op(
        &conn,
        &acct,
        &m1a,
        "set_starred",
        (Some("INBOX"), Some(1), Some(10)),
    );
    let op_star_m2 = insert_op(
        &conn,
        &acct,
        &m2a,
        "set_starred",
        (Some("[Gmail]/All Mail"), Some(2), Some(50)),
    );
    let out_1a = store
        .confirm_move(
            &acct,
            op_move_1a,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(50),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_1a,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: Some(m1a.id.clone()),
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert!(!exists(&conn, "messages", "message_id", m1a.id.as_str()));
    let flags_m2a: (i64, i64) = conn
        .query_row(
            "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m2a.id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        flags_m2a,
        (0, 1),
        "chained flag ops override both m1 & m2 defaults"
    );
    assert!(
        !exists(&conn, "pending_ops", "op_seq", &op_star_m1.to_string()),
        "older duplicate set_starred removed"
    );
    assert_eq!(
        op_coords(&conn, op_read_1a),
        (Some(String::from("[Gmail]/All Mail")), Some(2), Some(50))
    );
    assert_eq!(
        op_coords(&conn, op_star_m2),
        (Some(String::from("[Gmail]/All Mail")), Some(2), Some(50))
    );
    store.complete_pending_op(&acct, op_read_1a).await.unwrap();
    store.complete_pending_op(&acct, op_star_m2).await.unwrap();

    // Case 1b (BH-6 m2 flag fallback + Cached > HeadersOnly):
    // m1 is Cached with stale (is_unread=1, is_starred=0), m2 is HeadersOnly with fresh (0, 1).
    // No chained flag ops -> m1 wins as keeper (Cached > HeadersOnly) and inherits m2's fresher (0, 1).
    let t1b = ThreadId::new_v7();
    let m1b = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 11,
        rfc: Some("fallback@example.com"),
    };
    let m2b = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 51,
        rfc: Some("fallback@example.com"),
    };
    seed(&conn, &acct, &t1b, &[&m1b, &m2b]);
    conn.execute(
        "UPDATE messages SET body_state = 'HeadersOnly', is_unread = 0, is_starred = 1 WHERE message_id = ?1",
        params![m2b.id.as_str()],
    )
    .unwrap();
    let op_move_1b = insert_op(
        &conn,
        &acct,
        &m1b,
        "archive",
        (Some("INBOX"), Some(1), Some(11)),
    );
    let out_1b = store
        .confirm_move(
            &acct,
            op_move_1b,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(51),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_1b.pruned,
        Some(m2b.id.clone()),
        "Cached m1 beats HeadersOnly m2"
    );
    assert!(out_1b.resolved);
    let m1b_state: (Option<String>, Option<u32>, i64, i64) = conn
        .query_row(
            "SELECT remote_folder_name, uid, is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m1b.id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        m1b_state,
        (Some(String::from("[Gmail]/All Mail")), Some(51), 0, 1),
        "m1 inherits destination coords and fresher m2 flags"
    );

    // Case 2 (VG-3 chained move collapse + latest_move_folder propagation + earlier deferred op + ECH-3 append guard):
    let t2 = ThreadId::new_v7();
    let m1c = Seed {
        id: MessageId::new_v7(),
        folder: "trash",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 12,
        rfc: Some("chainmove@example.com"),
    };
    let m2c = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 52,
        rfc: Some("chainmove@example.com"),
    };
    seed(&conn, &acct, &t2, &[&m1c, &m2c]);
    let op_early_star = insert_op(
        &conn,
        &acct,
        &m1c,
        "set_starred",
        (Some("INBOX"), None, None),
    );
    // Superseded earlier move op (`op_seq < op_move_1c`) must be deleted rather than rebound.
    let op_superseded_move = insert_op(
        &conn,
        &acct,
        &m1c,
        "mark_not_junk",
        (Some("INBOX"), None, None),
    );
    let op_move_1c = insert_op(
        &conn,
        &acct,
        &m1c,
        "archive",
        (Some("INBOX"), Some(1), Some(12)),
    );
    let op_trash_m1 = insert_op(
        &conn,
        &acct,
        &m1c,
        "move_to_trash",
        (Some("INBOX"), Some(1), Some(12)),
    );
    let op_trash_m2 = insert_op(
        &conn,
        &acct,
        &m2c,
        "move_to_trash",
        (Some("[Gmail]/All Mail"), Some(2), Some(52)),
    );
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'chainmove@example.com', '01900000-0000-7000-8000-000000000777', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m1c.id.as_str()],
    )
    .unwrap();
    let op_append = conn.last_insert_rowid();

    let out_2 = store
        .confirm_move(
            &acct,
            op_move_1c,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(52),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_2,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: Some(m1c.id.clone()),
            rebound_earlier_ops: true,
            merged_thread: None,
        }
    );
    assert!(
        !exists(
            &conn,
            "pending_ops",
            "op_seq",
            &op_superseded_move.to_string()
        ),
        "superseded earlier move op must be deleted during collapse"
    );
    let m2c_folder: String = conn
        .query_row(
            "SELECT standard_folder FROM messages WHERE message_id = ?1",
            params![m2c.id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        m2c_folder, "trash",
        "latest_move_folder propagates onto keeper"
    );
    assert!(
        !exists(&conn, "pending_ops", "op_seq", &op_trash_m1.to_string()),
        "duplicate move_to_trash deduplicated"
    );
    assert_eq!(
        op_coords(&conn, op_trash_m2),
        (Some(String::from("[Gmail]/All Mail")), Some(2), Some(52))
    );
    assert_eq!(
        op_coords(&conn, op_early_star),
        (Some(String::from("[Gmail]/All Mail")), Some(2), Some(52)),
        "earlier deferred op rebound onto keeper"
    );
    let append_mid: Option<String> = conn
        .query_row(
            "SELECT message_id FROM pending_ops WHERE op_seq = ?1",
            params![op_append],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        append_mid, None,
        "append_to_sent was never retargeted onto keeper"
    );
    store
        .complete_pending_op(&acct, op_early_star)
        .await
        .unwrap();
    store.complete_pending_op(&acct, op_trash_m2).await.unwrap();
    store.complete_pending_op(&acct, op_append).await.unwrap();

    // Case 3 (BH-14b cached non-inline attachment preservation): both Cached, m1 has cached PDF, m2 RemoteOnly.
    let t3 = ThreadId::new_v7();
    let m1d = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 13,
        rfc: Some("cached-att@example.com"),
    };
    let m2d = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 53,
        rfc: Some("cached-att@example.com"),
    };
    seed(&conn, &acct, &t3, &[&m1d, &m2d]);
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, filename, mime_type, size_bytes, is_inline, blob_uuid, blob_state) \
         VALUES ('att-m1', ?1, ?2, 'doc.pdf', 'application/pdf', 100, 0, 'blob-1', 'Cached')",
        params![acct.as_str(), m1d.id.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, filename, mime_type, size_bytes, is_inline, blob_uuid, blob_state) \
         VALUES ('att-m2', ?1, ?2, 'doc.pdf', 'application/pdf', 100, 0, NULL, 'RemoteOnly')",
        params![acct.as_str(), m2d.id.as_str()],
    )
    .unwrap();
    let op_move_1d = insert_op(
        &conn,
        &acct,
        &m1d,
        "archive",
        (Some("INBOX"), Some(1), Some(13)),
    );
    let out_3 = store
        .confirm_move(
            &acct,
            op_move_1d,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(53),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_3.pruned,
        Some(m2d.id.clone()),
        "m1 wins to preserve cached non-inline attachment"
    );
    assert!(exists(&conn, "attachments", "attachment_id", "att-m1"));

    // Case 4 (BH-4/VG-O1/ECH-1 message_id IS NULL substring-collision guard):
    conn.execute(
        "INSERT OR REPLACE INTO folder_mappings ( \
            account_id, standard_folder, remote_folder_name, source, updated_at_ms \
         ) VALUES (?1, 'trash', 'Trash', 'special_use', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    let t4 = ThreadId::new_v7();
    let unrelated = Seed {
        id: MessageId::new_v7(),
        folder: "trash",
        remote: "Trash",
        uidvalidity: 9,
        uid: 77,
        rfc: Some("other-foo@example.com"),
    };
    seed(&conn, &acct, &t4, &[&unrelated]);
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 90, 'foo@example.com', 'move_to_trash', '', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_move = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 90, 'foo@example.com', 'expunge', '', 1001)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_expunge = conn.last_insert_rowid();
    let out_4 = store
        .confirm_move(
            &acct,
            op_null_move,
            ConfirmedMove {
                dest_remote_folder: String::from("Trash"),
                dest_uidvalidity: 9,
                dest_uid: None,
                existing_dest_uid: Some(77),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert!(
        !out_4.resolved,
        "mismatched rfc_message_id must not resolve"
    );
    assert_eq!(
        op_coords(&conn, op_null_expunge),
        (Some(String::from("Trash")), Some(9), None),
        "chained expunge must not target unrelated UID 77"
    );
    let trash_tomb_case4: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones \
             WHERE account_id = ?1 AND standard_folder = 'trash' \
               AND rfc_message_id_lower = 'foo@example.com'",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        trash_tomb_case4, 1,
        "detaching a chained message_id IS NULL expunge op onto mapped Trash must upsert a 'trash' tombstone"
    );
    store
        .complete_pending_op(&acct, op_null_expunge)
        .await
        .unwrap();

    // Case 4b (VG-O1): matched `message_id IS NULL` + `existing_dest_uid` deduplicates against
    // existing `message_id IS NULL` dest ops while ignoring live `message_id IS NOT NULL` ops.
    let op_live_expunge = insert_op(
        &conn,
        &acct,
        &unrelated,
        "expunge",
        (Some("Trash"), Some(9), Some(77)),
    );
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 91, 'OTHER-FOO@example.com', 'move_to_trash', '', 1002)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_move_match = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 91, 'OTHER-FOO@example.com', 'expunge', '', 1003)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_expunge_match = conn.last_insert_rowid();
    let out_4b = store
        .confirm_move(
            &acct,
            op_null_move_match,
            ConfirmedMove {
                dest_remote_folder: String::from("Trash"),
                dest_uidvalidity: 9,
                dest_uid: None,
                existing_dest_uid: Some(77),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert!(
        out_4b.resolved,
        "case-insensitive matching rfc_message_id resolves"
    );
    assert_eq!(
        op_coords(&conn, op_null_expunge_match),
        (Some(String::from("Trash")), Some(9), Some(77)),
        "live message_id IS NOT NULL op must not suppress retargeting a message_id IS NULL expunge"
    );
    store
        .complete_pending_op(&acct, op_live_expunge)
        .await
        .unwrap();
    store
        .complete_pending_op(&acct, op_null_expunge_match)
        .await
        .unwrap();

    // Case 4c: duplicate `message_id IS NULL` expunge DELETE branch + same-coord self-preservation.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'Trash', 9, 77, 'other-foo@example.com', 'expunge', '', 1004)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_dest_null_expunge = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 92, 'other-foo@example.com', 'move_to_trash', '', 1005)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_move_dup = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', 1, 92, 'other-foo@example.com', 'expunge', '', 1006)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_null_expunge_dup = conn.last_insert_rowid();
    let out_4c = store
        .confirm_move(
            &acct,
            op_null_move_dup,
            ConfirmedMove {
                dest_remote_folder: String::from("Trash"),
                dest_uidvalidity: 9,
                dest_uid: None,
                existing_dest_uid: Some(77),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert!(out_4c.resolved);
    assert!(
        !exists(
            &conn,
            "pending_ops",
            "op_seq",
            &op_null_expunge_dup.to_string()
        ),
        "duplicate chained message_id IS NULL expunge must be deleted when dest already has one"
    );
    assert!(exists(
        &conn,
        "pending_ops",
        "op_seq",
        &op_dest_null_expunge.to_string()
    ));
    store
        .complete_pending_op(&acct, op_dest_null_expunge)
        .await
        .unwrap();

    // Same-coord self-preservation: `(src, uv, uid) == (dest, dest_uv, target_uid)` must NOT delete chained expunge.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'Trash', 9, 77, 'other-foo@example.com', 'move_to_trash', '', 1007)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_same_coord_move = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'Trash', 9, 77, 'other-foo@example.com', 'expunge', '', 1008)",
        params![acct.as_str()],
    )
    .unwrap();
    let op_same_coord_expunge = conn.last_insert_rowid();
    let out_4d = store
        .confirm_move(
            &acct,
            op_same_coord_move,
            ConfirmedMove {
                dest_remote_folder: String::from("Trash"),
                dest_uidvalidity: 9,
                dest_uid: None,
                existing_dest_uid: Some(77),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert!(out_4d.resolved);
    assert!(
        exists(
            &conn,
            "pending_ops",
            "op_seq",
            &op_same_coord_expunge.to_string()
        ),
        "same-coord message_id IS NULL move must preserve its own chained expunge op"
    );
    store
        .complete_pending_op(&acct, op_same_coord_expunge)
        .await
        .unwrap();

    // Case 5 (ECH-12 !exists unmatched prune_if_unmatched: true):
    let t5 = ThreadId::new_v7();
    let m_unmatched = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 14,
        rfc: Some("vanished@example.com"),
    };
    seed(&conn, &acct, &t5, &[&m_unmatched]);
    let op_unmatched = insert_op(
        &conn,
        &acct,
        &m_unmatched,
        "archive",
        (Some("INBOX"), Some(1), Some(14)),
    );
    let out_5 = store
        .confirm_move(
            &acct,
            op_unmatched,
            ConfirmedMove {
                dest_remote_folder: String::from("Trash"),
                dest_uidvalidity: 9,
                dest_uid: None,
                existing_dest_uid: Some(77),
                prune_if_unmatched: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_5,
        ConfirmMoveOutcome {
            resolved: false,
            pruned: Some(m_unmatched.id.clone()),
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert!(!exists(
        &conn,
        "messages",
        "message_id",
        m_unmatched.id.as_str()
    ));

    // Case 6 (BH-5/VG-O2/ECH-4 cross-thread collapse reparents local_drafts & outbox_items + demotes older QuickReply):
    let t_loser = ThreadId::new_v7();
    let t_keeper = ThreadId::new_v7();
    let m_loser = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 15,
        rfc: Some("xthread@example.com"),
    };
    let m_keeper = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 55,
        rfc: Some("xthread@example.com"),
    };
    seed(&conn, &acct, &t_loser, &[&m_loser]);
    seed(&conn, &acct, &t_keeper, &[&m_keeper]);
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('draft-older', ?1, ?2, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_loser.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('draft-newer', ?1, ?2, 'QuickReply', '2026-12-01T00:00:01Z', 2000)",
        params![acct.as_str(), t_keeper.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO outbox_items (outbox_id, account_id, thread_id, from_display_name, from_email, \
            rfc_message_id, state, eml_blob_path, created_at, created_at_ms, updated_at, updated_at_ms) \
         VALUES ('outbox-1', ?1, ?2, 'Me', 'me@example.test', 'ob@example.test', 'failed', 'sent.eml', \
            '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_loser.as_str()],
    )
    .unwrap();
    let op_xthread = insert_op(
        &conn,
        &acct,
        &m_loser,
        "archive",
        (Some("INBOX"), Some(1), Some(15)),
    );
    let out_6 = store
        .confirm_move(
            &acct,
            op_xthread,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(55),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(out_6.pruned, Some(m_loser.id.clone()));
    assert_eq!(
        out_6.merged_thread,
        Some(ThreadMergeRecord {
            account_id: acct.clone(),
            surviving_thread_id: t_keeper.clone(),
            merged_thread_ids: vec![t_loser.clone()],
        }),
        "cross-thread collapse must return ThreadMergeRecord for CoreEvent::ThreadMerged"
    );
    assert!(!exists(&conn, "threads", "thread_id", t_loser.as_str()));
    let draft_older: (Option<String>, String) = conn
        .query_row(
            "SELECT thread_id, draft_kind FROM local_drafts WHERE draft_id = 'draft-older'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        draft_older,
        (Some(t_keeper.as_str().to_owned()), String::from("Composer")),
        "older QuickReply reparented and demoted to Composer"
    );
    let outbox_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM outbox_items WHERE outbox_id = 'outbox-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        outbox_tid.as_deref(),
        Some(t_keeper.as_str()),
        "outbox item reparented onto surviving thread instead of NULL"
    );

    // Case 7 (BH-8 canonical_remote_folder_name & M2 == M1):
    let t7 = ThreadId::new_v7();
    let m_same = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 16,
        rfc: Some("same@example.com"),
    };
    seed(&conn, &acct, &t7, &[&m_same]);
    let op_same = insert_op(
        &conn,
        &acct,
        &m_same,
        "mark_not_junk",
        (Some("INBOX"), Some(1), Some(16)),
    );
    let out_7 = store
        .confirm_move(
            &acct,
            op_same,
            ConfirmedMove {
                dest_remote_folder: String::from("inbox"),
                dest_uidvalidity: 1,
                dest_uid: None,
                existing_dest_uid: Some(16),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_7,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m_same.id),
        (Some(String::from("INBOX")), Some(1), Some(16))
    );

    // Case 8 (non-collapse `rebind_message_and_ops_sync` with `dest_uid: Some(...)`):
    // earlier deferred flag op rebounds (`rebound_earlier_ops = true`), superseded earlier move op is
    // deleted, and `append_to_sent` op is untouched.
    let t8 = ThreadId::new_v7();
    let m_rebind = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 17,
        rfc: Some("rebind-noncollapse@example.com"),
    };
    seed(&conn, &acct, &t8, &[&m_rebind]);
    let op_rebind_early_flag = insert_op(
        &conn,
        &acct,
        &m_rebind,
        "set_read",
        (Some("INBOX"), None, None),
    );
    let op_rebind_superseded_move = insert_op(
        &conn,
        &acct,
        &m_rebind,
        "move_to_trash",
        (Some("INBOX"), None, None),
    );
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'rebind-noncollapse@example.com', '01900000-0000-7000-8000-000000000888', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_rebind.id.as_str()],
    )
    .unwrap();
    let op_rebind_append = conn.last_insert_rowid();
    let op_rebind_move = insert_op(
        &conn,
        &acct,
        &m_rebind,
        "archive",
        (Some("INBOX"), Some(1), Some(17)),
    );
    let out_8 = store
        .confirm_move(
            &acct,
            op_rebind_move,
            ConfirmedMove {
                dest_remote_folder: String::from("Archive"),
                dest_uidvalidity: 5,
                dest_uid: Some(88),
                existing_dest_uid: None,
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out_8,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: None,
            rebound_earlier_ops: true,
            merged_thread: None,
        }
    );
    assert_eq!(
        op_coords(&conn, op_rebind_early_flag),
        (Some(String::from("Archive")), Some(5), Some(88)),
        "earlier deferred flag op rebounds on non-collapse move"
    );
    assert!(
        !exists(
            &conn,
            "pending_ops",
            "op_seq",
            &op_rebind_superseded_move.to_string()
        ),
        "superseded earlier move op is deleted on non-collapse move"
    );
    assert_eq!(
        op_coords(&conn, op_rebind_append),
        (None, None, None),
        "append_to_sent coordinates must remain untouched"
    );
    store
        .complete_pending_op(&acct, op_rebind_early_flag)
        .await
        .unwrap();
    store
        .complete_pending_op(&acct, op_rebind_append)
        .await
        .unwrap();

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn complete_append_to_sent_canonicalizes_collapses_guards_unique_and_rebinds_null_ops() {
    let (root, store, acct, conn) = open_with_account("append-complete-store").await;

    let insert_append_op = |conn: &SyncConnection, msg_id: &MessageId, rfc: &str| -> i64 {
        conn.execute(
            "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
                expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
             VALUES (?1, ?2, NULL, NULL, NULL, ?3, '01900000-0000-7000-8000-000000000777', 'append_to_sent', '', 1000)",
            params![acct.as_str(), msg_id.as_str(), rfc],
        )
        .unwrap();
        conn.last_insert_rowid()
    };

    // Case 1: canonicalizes "inbox" -> "INBOX", preserves pending `trash` folder, rebinds earlier
    // and later non-`append_to_sent` NULL-coord ops, leaves sibling `append_to_sent` untouched.
    let t1 = ThreadId::new_v7();
    let m1 = MessageId::new_v7();
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t1.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'trash', NULL, NULL, NULL, 'c1@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 1, 0, 'Cached', 1000, 1000)",
        params![m1.as_str(), acct.as_str(), t1.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'c1@example.com', 'set_starred', 'true', 1000)",
        params![acct.as_str(), m1.as_str()],
    )
    .unwrap();
    let early_star = conn.last_insert_rowid();
    let append1 = insert_append_op(&conn, &m1, "c1@example.com");
    let sibling_append = insert_append_op(&conn, &m1, "c1@example.com");
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'c1@example.com', 'move_to_trash', '', 1000)",
        params![acct.as_str(), m1.as_str()],
    )
    .unwrap();
    let late_trash = conn.last_insert_rowid();

    let out1 = store
        .complete_append_to_sent(
            &acct,
            append1,
            String::from("inbox"),
            Some(7),
            Some(42),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        out1,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: None,
            rebound_earlier_ops: true,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m1),
        (Some(String::from("INBOX")), Some(7), Some(42))
    );
    let m1_folder: String = conn
        .query_row(
            "SELECT standard_folder FROM messages WHERE message_id = ?1",
            params![m1.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(m1_folder, "trash", "pending folder preserved");
    assert_eq!(
        op_coords(&conn, early_star),
        (Some(String::from("INBOX")), Some(7), Some(42))
    );
    assert_eq!(
        op_coords(&conn, late_trash),
        (Some(String::from("INBOX")), Some(7), Some(42))
    );
    assert_eq!(
        op_coords(&conn, sibling_append),
        (None, None, None),
        "sibling append_to_sent untouched"
    );

    // Case 2: `m2 == m1` via `existing_dest_uid` keeps `m1` bound and returns resolved=true.
    let out2 = store
        .complete_append_to_sent(
            &acct,
            sibling_append,
            String::from("INBOX"),
            Some(7),
            None,
            Some(42),
        )
        .await
        .unwrap();
    assert_eq!(
        out2,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m1),
        (Some(String::from("INBOX")), Some(7), Some(42))
    );

    // Case 3: cross-thread collapse with earlier move op on `m2` keeps `m2`'s move op
    // (`supersede_earlier_moves: false`), reparents drafts, and returns `ThreadMergeRecord`.
    let t_local = ThreadId::new_v7();
    let t_bound = ThreadId::new_v7();
    let m_local = MessageId::new_v7();
    let m_bound = Seed {
        id: MessageId::new_v7(),
        folder: "trash",
        remote: "Sent",
        uidvalidity: 9,
        uid: 88,
        rfc: Some("dup-sent@example.com"),
    };
    seed(&conn, &acct, &t_bound, &[&m_bound]);
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t_local.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'DUP-SENT@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 0, 'Cached', 1000, 1000)",
        params![m_local.as_str(), acct.as_str(), t_local.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('draft-append-loser', ?1, ?2, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_local.as_str()],
    )
    .unwrap();
    let m2_move_op = insert_op(
        &conn,
        &acct,
        &m_bound,
        "move_to_trash",
        (Some("Sent"), Some(9), None),
    );
    let append_dup = insert_append_op(&conn, &m_local, "DUP-SENT@example.com");

    let out3 = store
        .complete_append_to_sent(
            &acct,
            append_dup,
            String::from("Sent"),
            Some(9),
            None,
            Some(88),
        )
        .await
        .unwrap();
    assert_eq!(
        out3,
        ConfirmMoveOutcome {
            resolved: true,
            pruned: Some(m_local.clone()),
            rebound_earlier_ops: true,
            merged_thread: Some(ThreadMergeRecord {
                account_id: acct.clone(),
                surviving_thread_id: t_bound.clone(),
                merged_thread_ids: vec![t_local.clone()],
            }),
        }
    );
    assert!(
        exists(&conn, "pending_ops", "op_seq", &m2_move_op.to_string()),
        "append completion must not supersede m2's earlier move op"
    );
    assert_eq!(
        op_coords(&conn, m2_move_op),
        (Some(String::from("Sent")), Some(9), Some(88))
    );
    let reparented_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM local_drafts WHERE draft_id = 'draft-append-loser'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reparented_tid.as_deref(), Some(t_bound.as_str()));

    // Case 4: `dest_uid` UNIQUE guard and `existing_dest_uid` mismatched `rfc_id` both detach `m1`
    // without touching the unrelated occupant `m_bound` at UID 88.
    let t_other = ThreadId::new_v7();
    let m_other = MessageId::new_v7();
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t_other.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'different@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 0, 'Cached', 1000, 1000)",
        params![m_other.as_str(), acct.as_str(), t_other.as_str()],
    )
    .unwrap();
    let append_unique_guard = insert_append_op(&conn, &m_other, "different@example.com");
    let out4a = store
        .complete_append_to_sent(
            &acct,
            append_unique_guard,
            String::from("Sent"),
            Some(9),
            Some(88),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        out4a,
        ConfirmMoveOutcome {
            resolved: false,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m_other),
        (Some(String::from("Sent")), Some(9), None),
        "UNIQUE collision on different rfc_id detaches m1 cleanly"
    );
    assert_eq!(
        msg_coords(&conn, &m_bound.id),
        (Some(String::from("Sent")), Some(9), Some(88)),
        "unrelated occupant stays intact"
    );

    let append_mismatched_existing = insert_append_op(&conn, &m_other, "different@example.com");
    let out4b = store
        .complete_append_to_sent(
            &acct,
            append_mismatched_existing,
            String::from("Sent"),
            Some(9),
            None,
            Some(88),
        )
        .await
        .unwrap();
    assert_eq!(
        out4b,
        ConfirmMoveOutcome {
            resolved: false,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m_other),
        (Some(String::from("Sent")), Some(9), None)
    );

    // Case 4c: missing `existing_dest_uid` row (e.g. concurrently deleted) detaches cleanly.
    let append_missing_existing = insert_append_op(&conn, &m_other, "different@example.com");
    let out4c = store
        .complete_append_to_sent(
            &acct,
            append_missing_existing,
            String::from("Sent"),
            Some(9),
            None,
            Some(999),
        )
        .await
        .unwrap();
    assert_eq!(
        out4c,
        ConfirmMoveOutcome {
            resolved: false,
            pruned: None,
            rebound_earlier_ops: false,
            merged_thread: None,
        }
    );
    assert_eq!(
        msg_coords(&conn, &m_other),
        (Some(String::from("Sent")), Some(9), None)
    );

    // Case 5: Fallback never overwrites or detaches an already-bound `m1` (same-folder missing,
    // different-folder same-uidvalidity missing, or collision), and `rebind_local_sent_null_ops_sync`
    // leaves ops detached in another folder untouched.
    let t_bound_fb = ThreadId::new_v7();
    let m_bound_fb = Seed {
        id: MessageId::new_v7(),
        folder: "trash",
        remote: "Trash",
        uidvalidity: 9,
        uid: 77,
        rfc: Some("already-bound-fb@example.com"),
    };
    seed(&conn, &acct, &t_bound_fb, &[&m_bound_fb]);
    let append_fb_diff = insert_append_op(&conn, &m_bound_fb.id, "already-bound-fb@example.com");
    let out5a = store
        .complete_append_to_sent(
            &acct,
            append_fb_diff,
            String::from("Sent"),
            Some(9),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!out5a.resolved);
    assert_eq!(
        msg_coords(&conn, &m_bound_fb.id),
        (Some(String::from("Trash")), Some(9), Some(77)),
        "different-folder bound row must stay intact under missing fallback"
    );
    let append_fb_coll = insert_append_op(&conn, &m_bound_fb.id, "already-bound-fb@example.com");
    let out5b = store
        .complete_append_to_sent(
            &acct,
            append_fb_coll,
            String::from("Sent"),
            Some(9),
            Some(88),
            None,
        )
        .await
        .unwrap();
    assert!(!out5b.resolved);
    assert_eq!(
        msg_coords(&conn, &m_bound_fb.id),
        (Some(String::from("Trash")), Some(9), Some(77)),
        "collision fallback must not detach an already-bound row"
    );
    let fb_folder: String = conn
        .query_row(
            "SELECT standard_folder FROM messages WHERE message_id = ?1",
            params![m_bound_fb.id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fb_folder, "trash", "pending folder preserved on fallback");

    // Rebind folder guard: another-folder detached op stays untouched while NULL-folder op rebinds.
    let t_scope = ThreadId::new_v7();
    let m_scope = MessageId::new_v7();
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t_scope.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'scope@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 0, 'Cached', 1000, 1000)",
        params![m_scope.as_str(), acct.as_str(), t_scope.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Trash', 400, NULL, 'scope@example.com', 'set_starred', 'true', 1000)",
        params![acct.as_str(), m_scope.as_str()],
    )
    .unwrap();
    let other_folder_op = conn.last_insert_rowid();
    let append_scope = insert_append_op(&conn, &m_scope, "scope@example.com");
    let out5c = store
        .complete_append_to_sent(
            &acct,
            append_scope,
            String::from("Sent"),
            Some(9),
            Some(91),
            None,
        )
        .await
        .unwrap();
    assert!(out5c.resolved);
    assert!(!out5c.rebound_earlier_ops);
    assert_eq!(
        op_coords(&conn, other_folder_op),
        (Some(String::from("Trash")), Some(400), None),
        "op detached in another folder must not be rewritten back to Sent"
    );

    // Case 6: `keep_m1 == true` collapse when local Sent `m1` has a cached non-inline attachment.
    let t_att_local = ThreadId::new_v7();
    let t_att_remote = ThreadId::new_v7();
    let m_att_local = MessageId::new_v7();
    let m_att_remote = Seed {
        id: MessageId::new_v7(),
        folder: "sent",
        remote: "Sent",
        uidvalidity: 9,
        uid: 92,
        rfc: Some("att-dup@example.com"),
    };
    seed(&conn, &acct, &t_att_remote, &[&m_att_remote]);
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t_att_local.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'att-dup@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 1, 'Cached', 1000, 1000)",
        params![m_att_local.as_str(), acct.as_str(), t_att_local.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, content_id, filename, \
            mime_type, size_bytes, is_inline, blob_uuid, blob_state, imap_section) \
         VALUES ('01900000-0000-7000-8000-000000000901', ?1, ?2, NULL, 'doc.pdf', \
            'application/pdf', 12, 0, 'blob-1', 'Cached', NULL)",
        params![acct.as_str(), m_att_local.as_str()],
    )
    .unwrap();
    let append_keep_m1 = insert_append_op(&conn, &m_att_local, "att-dup@example.com");
    let out6 = store
        .complete_append_to_sent(
            &acct,
            append_keep_m1,
            String::from("Sent"),
            Some(9),
            None,
            Some(92),
        )
        .await
        .unwrap();
    assert_eq!(out6.pruned, Some(m_att_remote.id.clone()));
    assert_eq!(
        msg_coords(&conn, &m_att_local),
        (Some(String::from("Sent")), Some(9), Some(92))
    );
    assert!(!exists(
        &conn,
        "messages",
        "message_id",
        m_att_remote.id.as_str()
    ));

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn adopt_local_sent_ignores_append_to_sent_and_scopes_null_op_folder() {
    let (root, store, acct, conn) = open_with_account("adopt-local-sent-guards").await;

    let seed_local = |tid: &ThreadId, mid: &MessageId, rfc: &str| {
        conn.execute(
            "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
            params![tid.as_str(), acct.as_str()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
                remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
                subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
                has_attachments, body_state, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, ?4, 'Me', 'me@example.test', \
                'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 0, 'Cached', 1000, 1000)",
            params![mid.as_str(), acct.as_str(), tid.as_str(), rfc],
        )
        .unwrap();
    };

    // Case A: only `append_to_sent` queued -> adopts server flags, keeps append coords NULL,
    // and returns `rebound_pending_ops == false`.
    let t_only = ThreadId::new_v7();
    let m_only = MessageId::new_v7();
    seed_local(&t_only, &m_only, "adopt-append-only@example.com");
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'adopt-append-only@example.com', \
            '01900000-0000-7000-8000-000000000801', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_only.as_str()],
    )
    .unwrap();
    let append_only_seq = conn.last_insert_rowid();

    let parsed_only = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Sent,
            remote_folder_name: String::from("Sent"),
            uidvalidity: 15,
            uid: 301,
            internal_date_ms: Some(2000),
            size_bytes: 64,
            is_unread: true,
            is_starred: true,
            bodystructure_json: None,
            raw_bytes: b"From: me@example.test\r\nSubject: S\r\nMessage-ID: <adopt-append-only@example.com>\r\n\r\nBody\r\n".to_vec(),
            header_only: false,
        },
        2000,
    );
    let outcome_a = store
        .ingest_parsed_messages(&acct, vec![parsed_only])
        .await
        .unwrap();
    assert!(
        !outcome_a.rebound_pending_ops,
        "append_to_sent alone must not trigger rebound_pending_ops"
    );
    assert_eq!(
        op_coords(&conn, append_only_seq),
        (None, None, None),
        "append_to_sent must retain NULL coords"
    );
    let flags_a: (i64, i64) = conn
        .query_row(
            "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m_only.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        flags_a,
        (1, 1),
        "server flags applied when only append_to_sent is queued"
    );

    // Case B: `append_to_sent` + `set_starred` (NULL folder) + Trash-detached op -> rebounds
    // only `set_starred`, keeps local flags/folder, leaves `append_to_sent` and Trash op untouched.
    let t_both = ThreadId::new_v7();
    let m_both = MessageId::new_v7();
    seed_local(&t_both, &m_both, "adopt-both@example.com");
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'adopt-both@example.com', \
            '01900000-0000-7000-8000-000000000802', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_both.as_str()],
    )
    .unwrap();
    let append_both_seq = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'adopt-both@example.com', 'set_starred', 'true', 1000)",
        params![acct.as_str(), m_both.as_str()],
    )
    .unwrap();
    let star_seq = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Trash', 400, NULL, 'adopt-both@example.com', 'set_read', 'true', 1000)",
        params![acct.as_str(), m_both.as_str()],
    )
    .unwrap();
    let trash_detached_seq = conn.last_insert_rowid();

    let parsed_both = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Sent,
            remote_folder_name: String::from("Sent"),
            uidvalidity: 15,
            uid: 302,
            internal_date_ms: Some(2000),
            size_bytes: 64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: b"From: me@example.test\r\nSubject: S\r\nMessage-ID: <adopt-both@example.com>\r\n\r\nBody\r\n".to_vec(),
            header_only: false,
        },
        2000,
    );
    let outcome_b = store
        .ingest_parsed_messages(&acct, vec![parsed_both])
        .await
        .unwrap();
    assert!(outcome_b.rebound_pending_ops);
    assert_eq!(op_coords(&conn, append_both_seq), (None, None, None));
    assert_eq!(
        op_coords(&conn, star_seq),
        (Some(String::from("Sent")), Some(15), Some(302))
    );
    assert_eq!(
        op_coords(&conn, trash_detached_seq),
        (Some(String::from("Trash")), Some(400), None),
        "Trash-detached op must not be rewritten to Sent"
    );
    let flags_b: (i64, i64) = conn
        .query_row(
            "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m_both.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        flags_b,
        (0, 0),
        "local flags preserved while triage ops are pending"
    );

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn detached_rebind_and_already_bound_guard_ignore_append_to_sent_and_scope_folder() {
    let (root, store, acct, conn) = open_with_account("detached-rebind-append-guards").await;

    let seed_sent_msg = |tid: &ThreadId,
                         mid: &MessageId,
                         uidvalidity: Option<u32>,
                         uid: Option<u32>,
                         rfc: &str,
                         folder: &str| {
        conn.execute(
            "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
            params![tid.as_str(), acct.as_str()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
                remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
                subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
                has_attachments, body_state, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, 'Sent', ?5, ?6, ?7, 'Me', 'me@example.test', \
                'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 0, 'Cached', 1000, 1000)",
            params![
                mid.as_str(),
                acct.as_str(),
                tid.as_str(),
                folder,
                uidvalidity,
                uid,
                rfc
            ],
        )
        .unwrap();
    };

    let make_sent_parsed = |uid: u32, rfc: &str, is_unread: bool, is_starred: bool| {
        parse_imap_message(
            &RawImapMessage {
                standard_folder: StandardFolder::Sent,
                remote_folder_name: String::from("Sent"),
                uidvalidity: 15,
                uid,
                internal_date_ms: Some(2000),
                size_bytes: 64,
                is_unread,
                is_starred,
                bodystructure_json: None,
                raw_bytes: format!(
                    "From: me@example.test\r\nSubject: S\r\nMessage-ID: <{rfc}>\r\n\r\nBody\r\n"
                )
                .into_bytes(),
                header_only: false,
            },
            2000,
        )
    };

    // Case A: detached row with `append_to_sent` alone refreshes server flags/folder,
    // preserves `append_to_sent` NULL coords, and reports `rebound_pending_ops = false`.
    let t_only = ThreadId::new_v7();
    let m_only = MessageId::new_v7();
    seed_sent_msg(&t_only, &m_only, None, None, "det-append-only@x", "archive");
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'det-append-only@x', \
            '01900000-0000-7000-8000-000000000811', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_only.as_str()],
    )
    .unwrap();
    let append_only_seq = conn.last_insert_rowid();

    let out_a = store
        .ingest_parsed_messages(
            &acct,
            vec![make_sent_parsed(401, "det-append-only@x", true, true)],
        )
        .await
        .unwrap();
    assert!(!out_a.rebound_pending_ops);
    assert_eq!(op_coords(&conn, append_only_seq), (None, None, None));
    let row_a: (i64, i64, String, Option<u32>, Option<u32>) = conn
        .query_row(
            "SELECT is_unread, is_starred, standard_folder, uidvalidity, uid \
             FROM messages WHERE message_id = ?1",
            params![m_only.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(row_a, (1, 1, String::from("sent"), Some(15), Some(401)));

    // Case B: detached row with `append_to_sent` + same/NULL-folder triage ops + other-folder
    // detached op -> rebounds only same/NULL-folder triage ops and preserves local flags/folder.
    let t_mix = ThreadId::new_v7();
    let m_mix = MessageId::new_v7();
    seed_sent_msg(&t_mix, &m_mix, None, None, "det-mix@x", "archive");
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'det-mix@x', \
            '01900000-0000-7000-8000-000000000812', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_mix.as_str()],
    )
    .unwrap();
    let mix_append = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Sent', NULL, NULL, 'det-mix@x', 'set_starred', 'true', 1000)",
        params![acct.as_str(), m_mix.as_str()],
    )
    .unwrap();
    let mix_same_folder = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'det-mix@x', 'set_read', 'true', 1000)",
        params![acct.as_str(), m_mix.as_str()],
    )
    .unwrap();
    let mix_null_folder = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Trash', 400, NULL, 'det-mix@x', 'move_to_trash', '', 1000)",
        params![acct.as_str(), m_mix.as_str()],
    )
    .unwrap();
    let mix_other_folder = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Sent', 15, 777, 'det-mix@x', 'set_read', 'false', 1000)",
        params![acct.as_str(), m_mix.as_str()],
    )
    .unwrap();
    let mix_concrete_uid = conn.last_insert_rowid();

    let out_b = store
        .ingest_parsed_messages(&acct, vec![make_sent_parsed(402, "det-mix@x", true, true)])
        .await
        .unwrap();
    assert!(out_b.rebound_pending_ops);
    assert_eq!(op_coords(&conn, mix_append), (None, None, None));
    assert_eq!(
        op_coords(&conn, mix_same_folder),
        (Some(String::from("Sent")), Some(15), Some(402))
    );
    assert_eq!(
        op_coords(&conn, mix_null_folder),
        (Some(String::from("Sent")), Some(15), Some(402))
    );
    assert_eq!(
        op_coords(&conn, mix_other_folder),
        (Some(String::from("Trash")), Some(400), None)
    );
    assert_eq!(
        op_coords(&conn, mix_concrete_uid),
        (Some(String::from("Sent")), Some(15), Some(777)),
        "non-append op with concrete source_uid must stay untouched"
    );
    let row_b: (i64, i64, String) = conn
        .query_row(
            "SELECT is_unread, is_starred, standard_folder FROM messages WHERE message_id = ?1",
            params![m_mix.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row_b, (0, 0, String::from("archive")));

    // Case C: already-bound row with ONLY `append_to_sent` refreshes server flags.
    let t_bound = ThreadId::new_v7();
    let m_bound = MessageId::new_v7();
    seed_sent_msg(
        &t_bound,
        &m_bound,
        Some(15),
        Some(403),
        "bound-append@x",
        "sent",
    );
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'bound-append@x', \
            '01900000-0000-7000-8000-000000000813', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m_bound.as_str()],
    )
    .unwrap();

    let out_c = store
        .ingest_parsed_messages(
            &acct,
            vec![make_sent_parsed(403, "bound-append@x", true, true)],
        )
        .await
        .unwrap();
    assert_eq!(out_c.updated, 1);
    let flags_c: (i64, i64) = conn
        .query_row(
            "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m_bound.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(flags_c, (1, 1));

    // Adding a non-append op alongside `append_to_sent` protects the already-bound row's flags.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'Sent', 15, 403, 'bound-append@x', 'set_read', 'false', 1001)",
        params![acct.as_str(), m_bound.as_str()],
    )
    .unwrap();
    let _ = store
        .ingest_parsed_messages(
            &acct,
            vec![make_sent_parsed(403, "bound-append@x", false, false)],
        )
        .await
        .unwrap();
    let flags_c_protected: (i64, i64) = conn
        .query_row(
            "SELECT is_unread, is_starred FROM messages WHERE message_id = ?1",
            params![m_bound.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        flags_c_protected,
        (1, 1),
        "non-append op alongside append_to_sent must keep already-bound local flags protected"
    );

    // Case D: `bind_orphaned_expunge_ops` scopes binding and tombstone clearing by folder:
    // `Some(Sent)` binds `(NULL | 'Sent')` and clears `'sent'` only; `Some(Trash)` binds `'Trash'`
    // only and clears `'trash'` only; `None` binds `'INBOX'` only without touching tombstones or
    // `NULL`-folder Sent ops.
    conn.execute(
        "INSERT INTO expunge_tombstones ( \
            account_id, standard_folder, rfc_message_id_lower, created_at_ms \
         ) VALUES \
            (?1, 'sent', 'mixed-orphan@x', 1000), \
            (?1, 'trash', 'mixed-orphan@x', 1000), \
            (?1, 'sent', 'inbox-orphan@x', 1000), \
            (?1, 'trash', 'inbox-orphan@x', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, NULL, NULL, NULL, 'Mixed-Orphan@X', 'move_to_trash', '', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    let orphan_move = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'Sent', 15, NULL, 'Mixed-Orphan@X', 'expunge', '', 1001)",
        params![acct.as_str()],
    )
    .unwrap();
    let orphan_expunge_sent = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'Trash', 400, NULL, 'Mixed-Orphan@X', 'expunge', '', 1002)",
        params![acct.as_str()],
    )
    .unwrap();
    let orphan_expunge_trash = conn.last_insert_rowid();

    let (canonical, rebound_earlier_sent) = store
        .bind_orphaned_expunge_ops(
            &acct,
            orphan_move,
            "Sent",
            15,
            410,
            "mixed-orphan@x",
            Some(StandardFolder::Sent),
        )
        .await
        .unwrap();
    assert_eq!(canonical, "Sent");
    assert!(!rebound_earlier_sent);
    assert_eq!(
        op_coords(&conn, orphan_move),
        (Some(String::from("Sent")), Some(15), Some(410))
    );
    assert_eq!(
        op_coords(&conn, orphan_expunge_sent),
        (Some(String::from("Sent")), Some(15), Some(410))
    );
    assert_eq!(
        op_coords(&conn, orphan_expunge_trash),
        (Some(String::from("Trash")), Some(400), None),
        "other-folder orphaned expunge op must not be rewritten to Sent"
    );
    let sent_tombstones: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones \
             WHERE account_id = ?1 AND standard_folder = 'sent' \
               AND rfc_message_id_lower = 'mixed-orphan@x'",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sent_tombstones, 0);
    let trash_tombstones_after_sent: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones \
             WHERE account_id = ?1 AND standard_folder = 'trash' \
               AND rfc_message_id_lower = 'mixed-orphan@x'",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        trash_tombstones_after_sent, 1,
        "Sent bind must not delete matching Trash tombstone"
    );

    // Trash bind rewrites only `source_remote_folder = 'Trash'` (not NULL) and clears only 'trash'.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, NULL, NULL, NULL, 'Mixed-Orphan@X', 'expunge', '', 1003)",
        params![acct.as_str()],
    )
    .unwrap();
    let orphan_null_after_sent = conn.last_insert_rowid();
    let (canonical_trash, rebound_earlier_trash) = store
        .bind_orphaned_expunge_ops(
            &acct,
            orphan_expunge_trash,
            "Trash",
            400,
            420,
            "mixed-orphan@x",
            Some(StandardFolder::Trash),
        )
        .await
        .unwrap();
    assert_eq!(canonical_trash, "Trash");
    assert!(!rebound_earlier_trash);
    assert_eq!(
        op_coords(&conn, orphan_expunge_trash),
        (Some(String::from("Trash")), Some(400), Some(420))
    );
    assert_eq!(
        op_coords(&conn, orphan_null_after_sent),
        (None, None, None),
        "Trash bind must leave NULL-folder Sent ops untouched"
    );
    let trash_tombstones_after_trash: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones \
             WHERE account_id = ?1 AND standard_folder = 'trash' \
               AND rfc_message_id_lower = 'mixed-orphan@x'",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trash_tombstones_after_trash, 0);

    // `None` bind (e.g. INBOX) binds only canonical INBOX ops, reports `rebound_earlier = true`
    // when invoked from the later expunge op, and leaves NULL ops + tombstones intact.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'INBOX', NULL, NULL, 'Inbox-Orphan@X', 'move_to_trash', '', 1004)",
        params![acct.as_str()],
    )
    .unwrap();
    let inbox_orphan_move = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'inbox', NULL, NULL, 'Inbox-Orphan@X', 'expunge', '', 1005)",
        params![acct.as_str()],
    )
    .unwrap();
    let inbox_orphan_expunge = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, NULL, NULL, NULL, 'Inbox-Orphan@X', 'move_to_trash', '', 1006)",
        params![acct.as_str()],
    )
    .unwrap();
    let inbox_same_rfc_null = conn.last_insert_rowid();
    let (canonical_inbox, rebound_earlier_inbox) = store
        .bind_orphaned_expunge_ops(
            &acct,
            inbox_orphan_expunge,
            "inbox",
            100,
            50,
            "inbox-orphan@x",
            None,
        )
        .await
        .unwrap();
    assert_eq!(canonical_inbox, "INBOX");
    assert!(
        rebound_earlier_inbox,
        "binding from later expunge op must report rebound_earlier = true for earlier move_to_trash"
    );
    assert_eq!(
        op_coords(&conn, inbox_orphan_move),
        (Some(String::from("INBOX")), Some(100), Some(50))
    );
    assert_eq!(
        op_coords(&conn, inbox_orphan_expunge),
        (Some(String::from("INBOX")), Some(100), Some(50))
    );
    assert_eq!(
        op_coords(&conn, inbox_same_rfc_null),
        (None, None, None),
        "INBOX bind must leave NULL-folder Sent ops untouched"
    );
    let untouched_tombstones: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones \
             WHERE account_id = ?1 AND rfc_message_id_lower = 'inbox-orphan@x'",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        untouched_tombstones, 2,
        "None tombstone_folder must leave both sent and trash tombstones intact"
    );

    // Case E: remapping or removing Sent/Trash via `apply_account_preference_update` (and
    // `persist_folder_discovery`) clears only that folder's `expunge_tombstones`.
    conn.execute(
        "INSERT OR REPLACE INTO folder_mappings ( \
            account_id, standard_folder, remote_folder_name, source, updated_at_ms \
         ) VALUES \
            (?1, 'sent', 'Sent', 'special_use', 1000), \
            (?1, 'trash', 'Trash', 'special_use', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    store
        .apply_account_preference_update(
            &acct,
            crate::domain::AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Sent,
                remote_folder_name: Some(String::from("Sent Items")),
            },
        )
        .await
        .unwrap();
    let remaining_after_sent_remap: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT standard_folder FROM expunge_tombstones \
                 WHERE account_id = ?1 ORDER BY standard_folder ASC",
            )
            .unwrap();
        stmt.query_map(params![acct.as_str()], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        remaining_after_sent_remap,
        vec![String::from("trash")],
        "remapping Sent must clear only 'sent' tombstones"
    );
    store
        .apply_account_preference_update(
            &acct,
            crate::domain::AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Trash,
                remote_folder_name: None,
            },
        )
        .await
        .unwrap();
    let remaining_after_trash_remove: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM expunge_tombstones WHERE account_id = ?1",
            params![acct.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        remaining_after_trash_remove, 0,
        "removing Trash mapping must clear 'trash' tombstones"
    );

    // Also verify `persist_folder_discovery` clears stale tombstones when Sent/Trash changes.
    conn.execute(
        "INSERT OR REPLACE INTO folder_mappings ( \
            account_id, standard_folder, remote_folder_name, source, updated_at_ms \
         ) VALUES \
            (?1, 'sent', 'Sent Old', 'special_use', 1000), \
            (?1, 'trash', 'Trash Keep', 'special_use', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO expunge_tombstones ( \
            account_id, standard_folder, rfc_message_id_lower, created_at_ms \
         ) VALUES \
            (?1, 'sent', 'disc-sent@x', 1000), \
            (?1, 'trash', 'disc-trash@x', 1000)",
        params![acct.as_str()],
    )
    .unwrap();
    store
        .persist_folder_discovery(
            &acct,
            crate::domain::ProviderKind::Custom,
            vec![
                crate::sync::folders::RemoteMailbox {
                    name: String::from("INBOX"),
                    special_use: None,
                    selectable: true,
                },
                crate::sync::folders::RemoteMailbox {
                    name: String::from("Sent New"),
                    special_use: Some(crate::sync::folders::SpecialUse::Sent),
                    selectable: true,
                },
                crate::sync::folders::RemoteMailbox {
                    name: String::from("Trash Keep"),
                    special_use: Some(crate::sync::folders::SpecialUse::Trash),
                    selectable: true,
                },
            ],
        )
        .await
        .unwrap();
    let remaining_after_discovery: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT standard_folder FROM expunge_tombstones \
                 WHERE account_id = ?1 ORDER BY standard_folder ASC",
            )
            .unwrap();
        stmt.query_map(params![acct.as_str()], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        remaining_after_discovery,
        vec![String::from("trash")],
        "persist_folder_discovery must clear tombstones only for changed/removed Sent/Trash"
    );

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn collapse_moved_duplicate_unifies_multi_message_threads_and_demotes_quick_replies() {
    let (root, store, acct, conn) = open_with_account("collapse-multi-thread-merge").await;

    let insert_outbox = |outbox_id: &str, tid: &ThreadId, rfc: &str| {
        conn.execute(
            "INSERT INTO outbox_items (
                outbox_id, account_id, thread_id, sender_identity_id, from_display_name, from_email,
                rfc_message_id, subject, to_addrs, cc_addrs, bcc_addrs, state, eml_blob_path,
                attachments_json, created_at, created_at_ms, updated_at, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, NULL, 'Me', 'me@example.test', ?4, 'S', '[]', '[]', '[]', 'pending',
                'outbox_blobs/x/sent.eml', '[]', '2026-12-01T10:00:00Z', 1000,
                '2026-12-01T10:00:00Z', 1000
             )",
            params![outbox_id, acct.as_str(), tid.as_str(), rfc],
        )
        .unwrap();
    };

    // Case A: `loser_remaining > 0 && keeper_remaining == 1`.
    // `m1` (local Sent with cached attachment) wins over `m2` in multi-message `t_conv`:
    // `m1` rehomes into `t_conv`, `t_local` draft/outbox reparent to `t_conv`, `t_local` deleted.
    let t_conv = ThreadId::parse("01900000-0000-7000-8000-000000000100").unwrap();
    let t_local = ThreadId::parse("01900000-0000-7000-8000-000000000050").unwrap();
    let m_parent = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 10,
        rfc: Some("conv-parent@example.com"),
    };
    let m2_remote = Seed {
        id: MessageId::new_v7(),
        folder: "sent",
        remote: "Sent",
        uidvalidity: 9,
        uid: 88,
        rfc: Some("conv-reply@example.com"),
    };
    seed(&conn, &acct, &t_conv, &[&m_parent, &m2_remote]);

    let m1_local = MessageId::new_v7();
    conn.execute(
        "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
            latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
        params![t_local.as_str(), acct.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (message_id, account_id, thread_id, standard_folder, \
            remote_folder_name, uidvalidity, uid, rfc_message_id, from_name, from_address, \
            subject, snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
            has_attachments, body_state, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'conv-reply@example.com', 'Me', 'me@example.test', \
            'S', 'P', '2026-12-01T10:00:00Z', 1000, 10, 0, 0, 1, 'Cached', 1000, 1000)",
        params![m1_local.as_str(), acct.as_str(), t_local.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, content_id, filename, \
            mime_type, size_bytes, is_inline, blob_uuid, blob_state, imap_section) \
         VALUES ('01900000-0000-7000-8000-000000000951', ?1, ?2, NULL, 'doc.pdf', \
            'application/pdf', 12, 0, 'blob-doc', 'Cached', NULL)",
        params![acct.as_str(), m1_local.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('draft-t-local', ?1, ?2, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_local.as_str()],
    )
    .unwrap();
    insert_outbox(
        "01900000-0000-7000-8000-000000000952",
        &t_local,
        "outbox-a@example.com",
    );
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, \
            expected_uidvalidity, source_uid, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, NULL, NULL, NULL, 'conv-reply@example.com', \
            '01900000-0000-7000-8000-000000000953', 'append_to_sent', '', 1000)",
        params![acct.as_str(), m1_local.as_str()],
    )
    .unwrap();
    let append_a = conn.last_insert_rowid();

    let out_a = store
        .complete_append_to_sent(
            &acct,
            append_a,
            String::from("Sent"),
            Some(9),
            None,
            Some(88),
        )
        .await
        .unwrap();
    assert_eq!(out_a.pruned, Some(m2_remote.id.clone()));
    assert_eq!(
        out_a.merged_thread,
        Some(ThreadMergeRecord {
            account_id: acct.clone(),
            surviving_thread_id: t_conv.clone(),
            merged_thread_ids: vec![t_local.clone()],
        })
    );
    assert!(!exists(&conn, "threads", "thread_id", t_local.as_str()));
    let m1_tid: String = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE message_id = ?1",
            params![m1_local.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(m1_tid, t_conv.as_str());
    let conv_count: i64 = conn
        .query_row(
            "SELECT message_count FROM threads WHERE thread_id = ?1",
            params![t_conv.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(conv_count, 2);
    let draft_a_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM local_drafts WHERE draft_id = 'draft-t-local'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(draft_a_tid.as_deref(), Some(t_conv.as_str()));
    let outbox_a_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM outbox_items WHERE outbox_id = '01900000-0000-7000-8000-000000000952'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outbox_a_tid.as_deref(), Some(t_conv.as_str()));

    // Case B: both threads have remaining messages (`loser_remaining > 0 && keeper_remaining > 1`).
    // Earliest UUIDv7 survives, all messages/drafts/outbox merge, older QuickReply demotes to Composer.
    let t_early = ThreadId::parse("01900000-0000-7000-8000-000000000200").unwrap();
    let t_late = ThreadId::parse("01900000-0000-7000-8000-000000000300").unwrap();
    let m_early_sib = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 20,
        rfc: Some("early-sib@example.com"),
    };
    let m_early_loser = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 70,
        rfc: Some("both-multi@example.com"),
    };
    let m_late_sib = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 21,
        rfc: Some("late-sib@example.com"),
    };
    let m_late_keeper = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 22,
        rfc: Some("both-multi@example.com"),
    };
    seed(&conn, &acct, &t_early, &[&m_early_sib, &m_early_loser]);
    seed(&conn, &acct, &t_late, &[&m_late_sib, &m_late_keeper]);
    // Give `m_late_keeper` a cached attachment so `keep_m1 == true` while `t_early < t_late`.
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, content_id, filename, \
            mime_type, size_bytes, is_inline, blob_uuid, blob_state, imap_section) \
         VALUES ('01900000-0000-7000-8000-000000000961', ?1, ?2, NULL, 'kept.pdf', \
            'application/pdf', 12, 0, 'blob-kept', 'Cached', NULL)",
        params![acct.as_str(), m_late_keeper.id.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('qr-old', ?1, ?2, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_early.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('qr-new', ?1, ?2, 'QuickReply', '2026-12-01T00:00:05Z', 5000)",
        params![acct.as_str(), t_late.as_str()],
    )
    .unwrap();
    insert_outbox(
        "01900000-0000-7000-8000-000000000962",
        &t_late,
        "outbox-b@example.com",
    );
    let move_op_b = insert_op(
        &conn,
        &acct,
        &m_late_keeper,
        "archive",
        (Some("INBOX"), Some(1), Some(22)),
    );

    let out_b = store
        .confirm_move(
            &acct,
            move_op_b,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(70),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(out_b.pruned, Some(m_early_loser.id.clone()));
    assert_eq!(
        out_b.merged_thread,
        Some(ThreadMergeRecord {
            account_id: acct.clone(),
            surviving_thread_id: t_early.clone(),
            merged_thread_ids: vec![t_late.clone()],
        })
    );
    assert!(!exists(&conn, "threads", "thread_id", t_late.as_str()));
    let merged_msgs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            params![t_early.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(merged_msgs, 3);
    let early_count: i64 = conn
        .query_row(
            "SELECT message_count FROM threads WHERE thread_id = ?1",
            params![t_early.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(early_count, 3);
    let qr_old: (Option<String>, String) = conn
        .query_row(
            "SELECT thread_id, draft_kind FROM local_drafts WHERE draft_id = 'qr-old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        qr_old,
        (Some(t_early.as_str().to_owned()), String::from("Composer"))
    );
    let qr_new: (Option<String>, String) = conn
        .query_row(
            "SELECT thread_id, draft_kind FROM local_drafts WHERE draft_id = 'qr-new'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        qr_new,
        (
            Some(t_early.as_str().to_owned()),
            String::from("QuickReply")
        )
    );
    let outbox_b_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM outbox_items WHERE outbox_id = '01900000-0000-7000-8000-000000000962'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outbox_b_tid.as_deref(), Some(t_early.as_str()));

    // Case C: both threads have remaining messages and `keeper.thread_id < loser.thread_id`.
    // Earliest UUIDv7 (`keeper.thread_id`) survives, `loser.thread_id` is absorbed and deleted.
    let t_keep_early = ThreadId::parse("01900000-0000-7000-8000-000000000400").unwrap();
    let t_lose_late = ThreadId::parse("01900000-0000-7000-8000-000000000500").unwrap();
    let m_keep_sib = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 30,
        rfc: Some("keep-early-sib@example.com"),
    };
    let m_keep_early = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 31,
        rfc: Some("both-multi-keep-early@example.com"),
    };
    let m_lose_sib = Seed {
        id: MessageId::new_v7(),
        folder: "inbox",
        remote: "INBOX",
        uidvalidity: 1,
        uid: 32,
        rfc: Some("lose-late-sib@example.com"),
    };
    let m_lose_late = Seed {
        id: MessageId::new_v7(),
        folder: "archive",
        remote: "[Gmail]/All Mail",
        uidvalidity: 2,
        uid: 71,
        rfc: Some("both-multi-keep-early@example.com"),
    };
    seed(&conn, &acct, &t_keep_early, &[&m_keep_sib, &m_keep_early]);
    seed(&conn, &acct, &t_lose_late, &[&m_lose_sib, &m_lose_late]);
    conn.execute(
        "INSERT INTO attachments (attachment_id, account_id, message_id, content_id, filename, \
            mime_type, size_bytes, is_inline, blob_uuid, blob_state, imap_section) \
         VALUES ('01900000-0000-7000-8000-000000000971', ?1, ?2, NULL, 'early.pdf', \
            'application/pdf', 12, 0, 'blob-early', 'Cached', NULL)",
        params![acct.as_str(), m_keep_early.id.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES ('qr-lose-late', ?1, ?2, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        params![acct.as_str(), t_lose_late.as_str()],
    )
    .unwrap();
    insert_outbox(
        "01900000-0000-7000-8000-000000000972",
        &t_lose_late,
        "outbox-c@example.com",
    );
    let move_op_c = insert_op(
        &conn,
        &acct,
        &m_keep_early,
        "archive",
        (Some("INBOX"), Some(1), Some(31)),
    );

    let out_c = store
        .confirm_move(
            &acct,
            move_op_c,
            ConfirmedMove {
                dest_remote_folder: String::from("[Gmail]/All Mail"),
                dest_uidvalidity: 2,
                dest_uid: None,
                existing_dest_uid: Some(71),
                prune_if_unmatched: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(out_c.pruned, Some(m_lose_late.id.clone()));
    assert_eq!(
        out_c.merged_thread,
        Some(ThreadMergeRecord {
            account_id: acct.clone(),
            surviving_thread_id: t_keep_early.clone(),
            merged_thread_ids: vec![t_lose_late.clone()],
        })
    );
    assert!(!exists(&conn, "threads", "thread_id", t_lose_late.as_str()));
    let c_msgs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            params![t_keep_early.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c_msgs, 3);
    let draft_c_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM local_drafts WHERE draft_id = 'qr-lose-late'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(draft_c_tid.as_deref(), Some(t_keep_early.as_str()));
    let outbox_c_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM outbox_items WHERE outbox_id = '01900000-0000-7000-8000-000000000972'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outbox_c_tid.as_deref(), Some(t_keep_early.as_str()));

    drop(conn);
    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(root);
}
