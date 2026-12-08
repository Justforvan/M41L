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
