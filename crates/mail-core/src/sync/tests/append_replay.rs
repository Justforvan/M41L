//! Story 4.3 provider-aware Sent reconciliation and append-to-sent replay.

use super::*;
use crate::domain::{OutboxId, PendingOpType};

use super::replay::{
    Harness, fast_timing, mock_folder, mock_msg, mock_state, pending_count, rows_for,
};

const SENT_UV: u32 = 300;
const LOCAL_RFC_ID: &str = "local-sent@example.com";
const LOCAL_MESSAGE_ID: &str = "00000000-0000-7000-8000-000000000123";
const LOCAL_THREAD_ID: &str = "00000000-0000-7000-8000-000000000456";

fn seed_local_sent_row(conn: &SyncConnection, account_id: &AccountId, body: &str) {
    let now = Timestamp::now();
    conn.execute(
        "INSERT INTO threads (
            thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
            is_unread, is_starred, message_count, created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, 'Local sent subject', 'Local snippet', ?3, ?4, 0, 0, 0, ?4, ?4
         )",
        rusqlite::params![
            LOCAL_THREAD_ID,
            account_id.as_str(),
            now.to_string(),
            now.as_millisecond()
        ],
    )
    .expect("seed thread");
    conn.execute(
        "INSERT INTO messages (
            message_id, account_id, thread_id, standard_folder, remote_folder_name, uidvalidity, uid,
            rfc_message_id, in_reply_to, references_json, from_name, from_address, to_json, cc_json,
            delivered_to, reply_to, subject, snippet, received_at, received_at_ms, size_bytes,
            is_unread, is_starred, has_attachments, body_state, bodystructure_json,
            created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, 'sent', NULL, NULL, NULL,
            ?4, NULL, '[]', 'Me', 'me@example.com', '[\"to@example.com\"]', '[]',
            NULL, NULL, 'Local sent subject', 'Local snippet', ?5, ?6, 32,
            0, 0, 0, 'Cached', NULL, ?6, ?6
         )",
        rusqlite::params![
            LOCAL_MESSAGE_ID,
            account_id.as_str(),
            LOCAL_THREAD_ID,
            LOCAL_RFC_ID,
            now.to_string(),
            now.as_millisecond()
        ],
    )
    .expect("seed local sent message");
    conn.execute(
        "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
         VALUES (?1, NULL, ?2, ?3)",
        rusqlite::params![LOCAL_MESSAGE_ID, body, now.as_millisecond()],
    )
    .expect("seed local sent body");
}

#[tokio::test]
async fn sent_sync_adopts_a_local_uidless_row_without_duplicating_it() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "sent-reconcile",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    {
        let conn = harness.db();
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy");
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
    }

    {
        let mut state = harness.imap.state.lock().unwrap();
        state
            .folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(mock_msg(7, Some(LOCAL_RFC_ID), "Local sent subject", false));
    }

    let _ = harness.sync_once().await;

    let conn = harness.db();
    let rows = rows_for(&conn, LOCAL_RFC_ID);
    assert_eq!(
        rows.len(),
        1,
        "sync must adopt, never duplicate, the local Sent row"
    );
    assert_eq!(rows[0].0, LOCAL_MESSAGE_ID);
    assert_eq!(rows[0].1.as_deref(), Some("Sent"));
    assert_eq!(rows[0].2, Some(SENT_UV));
    assert_eq!(rows[0].3, Some(7));
    assert_eq!(rows[0].4, StandardFolder::Sent.as_db_str());

    let body: String = conn
        .query_row(
            "SELECT raw_plain FROM message_bodies WHERE message_id = ?1",
            rusqlite::params![LOCAL_MESSAGE_ID],
            |row| row.get(0),
        )
        .expect("local body");
    assert_eq!(body, "Local sent body");

    harness.finish().await;
}

#[tokio::test]
async fn pending_append_to_sent_appends_updates_coordinates_and_prunes_blobs() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-replay",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let outbox_id = OutboxId::new_v7();
    {
        let conn = harness.db();
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy");
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
        conn.execute(
            "INSERT INTO pending_ops (
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
                rfc_message_id, outbox_id, op_type, payload, created_at_ms
             ) VALUES (?1, ?2, NULL, NULL, NULL, ?3, ?4, ?5, '', ?6)",
            rusqlite::params![
                harness.acct_id.as_str(),
                LOCAL_MESSAGE_ID,
                LOCAL_RFC_ID,
                outbox_id.as_str(),
                PendingOpType::AppendToSent.as_db_str(),
                Timestamp::now().as_millisecond()
            ],
        )
        .expect("seed append op");
    }
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nLocal sent body\r\n";
    let eml_path = harness.paths.outbox_eml_path(&harness.acct_id, &outbox_id);
    std::fs::create_dir_all(eml_path.parent().unwrap()).expect("outbox dir");
    std::fs::write(&eml_path, eml).expect("write eml");

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "APPEND Sent"),
        "replay must APPEND to the mapped Sent folder: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0, "completed append op is deleted");
    let rows = rows_for(&conn, LOCAL_RFC_ID);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.as_deref(), Some("Sent"));
    assert_eq!(rows[0].2, Some(SENT_UV));
    assert_eq!(rows[0].3, Some(1), "APPEND assigns the next Sent UID");
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "the outbox snapshot is pruned after a successful append"
    );

    harness.finish().await;
}

fn seed_pending_append(
    harness: &Harness,
    outbox_id: &OutboxId,
    message_id: Option<&str>,
    eml: &[u8],
) {
    let conn = harness.db();
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .expect("busy");
    conn.execute(
        "INSERT INTO pending_ops (
            account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
            rfc_message_id, outbox_id, op_type, payload, created_at_ms
         ) VALUES (?1, ?2, NULL, NULL, NULL, ?3, ?4, ?5, '', ?6)",
        rusqlite::params![
            harness.acct_id.as_str(),
            message_id,
            LOCAL_RFC_ID,
            outbox_id.as_str(),
            PendingOpType::AppendToSent.as_db_str(),
            Timestamp::now().as_millisecond()
        ],
    )
    .expect("seed append op");
    let eml_path = harness.paths.outbox_eml_path(&harness.acct_id, outbox_id);
    std::fs::create_dir_all(eml_path.parent().unwrap()).expect("outbox dir");
    std::fs::write(&eml_path, eml).expect("write eml");
}

#[tokio::test]
async fn pending_append_without_mapped_sent_folder_defers_without_append_or_prune() {
    let harness_state = mock_state(Vec::new(), false);
    let mut harness = Harness::boot(
        "append-no-sent-folder",
        harness_state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, None, eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry.starts_with("APPEND")),
        "unmapped Sent must not APPEND: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 1, "the append op stays queued");
    assert!(
        harness
            .paths
            .outbox_eml_path(&harness.acct_id, &outbox_id)
            .exists(),
        "the stored EML must stay for the next sync"
    );
    assert!(
        harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "outbox blobs must not be pruned while deferred"
    );

    harness.finish().await;
}

#[tokio::test]
async fn rejected_append_defers_the_op_and_keeps_blobs() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-rejected",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    harness.imap.state.lock().unwrap().reject_next_appends = 1;

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, None, eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "APPEND Sent"),
        "the rejection path must attempt the APPEND: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 1, "the rejected op stays queued");
    assert!(
        harness
            .paths
            .outbox_eml_path(&harness.acct_id, &outbox_id)
            .exists(),
        "rejection must not prune the stored EML"
    );
    assert!(
        harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "rejection must not prune outbox blobs"
    );

    harness.finish().await;
}

#[tokio::test]
async fn pending_append_skips_append_when_the_sent_copy_already_exists() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-existing-copy",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    {
        let conn = harness.db();
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy");
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
    }
    {
        let mut state = harness.imap.state.lock().unwrap();
        state
            .folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(mock_msg(1, Some(LOCAL_RFC_ID), "Local sent subject", false));
    }

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry == "APPEND Sent"),
        "an existing Sent copy must not be appended again: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0, "the append op completes");
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "the outbox snapshot is pruned after completing the op"
    );

    harness.finish().await;
}

#[tokio::test]
async fn append_completion_keeps_an_existing_uid_when_the_search_cannot_pick_one() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-keep-uid",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    {
        let conn = harness.db();
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
        conn.execute(
            "UPDATE messages SET remote_folder_name = 'Sent', uidvalidity = ?1, uid = 1 \
             WHERE message_id = ?2",
            rusqlite::params![SENT_UV, LOCAL_MESSAGE_ID],
        )
        .expect("bind local sent coordinates");
    }
    {
        let mut state = harness.imap.state.lock().unwrap();
        state
            .folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(mock_msg(1, Some(LOCAL_RFC_ID), "Local sent subject", false));
    }

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry == "APPEND Sent"),
        "the already-synced copy must not be appended again: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0, "the append op completes");
    let uid: Option<u32> = conn
        .query_row(
            "SELECT uid FROM messages WHERE message_id = ?1",
            rusqlite::params![LOCAL_MESSAGE_ID],
            |row| row.get(0),
        )
        .expect("read local sent uid");
    assert_eq!(
        uid,
        Some(1),
        "completion must not clear an already-bound uid"
    );

    harness.finish().await;
}

#[tokio::test]
async fn append_lookup_failure_defers_without_appending_a_duplicate() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-lookup-failed",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    {
        let mut state = harness.imap.state.lock().unwrap();
        state
            .folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(mock_msg(1, Some(LOCAL_RFC_ID), "Local sent subject", false));
        state.fail_header_search = true;
    }

    {
        let conn = harness.db();
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy");
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
    }

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry.starts_with("APPEND")),
        "a failed Sent lookup must not append a possible duplicate: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(
        pending_count(&conn),
        1,
        "the op stays queued for the next sync"
    );
    assert!(
        harness
            .paths
            .outbox_eml_path(&harness.acct_id, &outbox_id)
            .exists(),
        "the stored EML must stay for the next sync"
    );

    harness.finish().await;
}

#[tokio::test]
async fn sync_sent_reconciliation_purges_the_uncertain_outbox_directory() {
    let mut state = mock_state(Vec::new(), false);
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "reconcile-outbox-blob",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let outbox_id = OutboxId::new_v7();
    {
        let conn = harness.db();
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy");
        conn.execute(
            "INSERT INTO outbox_items (
                outbox_id, account_id, thread_id, sender_identity_id, from_display_name,
                from_email, rfc_message_id, subject, to_addrs, cc_addrs, bcc_addrs, state,
                error_code, error_class, eml_blob_path, attachments_json, created_at,
                created_at_ms, updated_at, updated_at_ms
             ) VALUES (
                ?1, ?2, NULL, NULL, 'Me', 'me@example.com', ?3, 'Local sent subject',
                '[\"to@example.com\"]', '[]', '[]', 'uncertain', NULL, 'smtp_timeout',
                'sent.eml', '[]', '2026-12-06T00:00:00Z', 1000, '2026-12-06T00:00:00Z', 1000
             )",
            rusqlite::params![outbox_id.as_str(), harness.acct_id.as_str(), LOCAL_RFC_ID,],
        )
        .expect("seed uncertain outbox row");
    }
    let eml_path = harness.paths.outbox_eml_path(&harness.acct_id, &outbox_id);
    std::fs::create_dir_all(eml_path.parent().unwrap()).expect("outbox dir");
    std::fs::write(
        &eml_path,
        b"From: me@example.com\r\nSubject: x\r\n\r\nBody\r\n",
    )
    .expect("write eml");
    {
        let mut state = harness.imap.state.lock().unwrap();
        state
            .folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(mock_msg(1, Some(LOCAL_RFC_ID), "Local sent subject", false));
    }

    let _ = harness.sync_once().await;

    let conn = harness.db();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM outbox_items WHERE outbox_id = ?1",
            rusqlite::params![outbox_id.as_str()],
            |row| row.get(0),
        )
        .expect("count outbox rows");
    assert_eq!(rows, 0, "the reconciled uncertain row is deleted");
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "sync purges the reconciled outbox snapshot after commit"
    );

    harness.finish().await;
}
