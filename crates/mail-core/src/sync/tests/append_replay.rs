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

#[tokio::test]
async fn append_ignores_substring_collision_and_unselectable_sent_defers_pre_append() {
    let mut state = mock_state(Vec::new(), false);
    state.substring_header_search = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(
            SENT_UV,
            Some(SpecialUse::Sent),
            vec![mock_msg(
                50,
                Some("x-local-sent@example.com-y"),
                "Unrelated substring hit",
                false,
            )],
        ),
    );
    let mut harness = Harness::boot(
        "append-substring-collision",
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
    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    // Pre-APPEND unselectable Sent -> Unavailable -> defers without appending.
    harness
        .imap
        .state
        .lock()
        .unwrap()
        .fail_select_folders
        .insert(String::from("Sent"));
    let _ = harness.sync_once().await;
    assert!(
        !harness
            .ops_log()
            .iter()
            .any(|entry| entry.starts_with("APPEND")),
        "unselectable Sent must defer pre-APPEND"
    );
    assert_eq!(pending_count(&harness.db()), 1);

    // Re-enable Sent: substring collision UID 50 must be rejected via uid_fetch_headers so APPEND runs.
    harness.clear_ops_log();
    harness
        .imap
        .state
        .lock()
        .unwrap()
        .fail_select_folders
        .clear();
    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "APPEND Sent"),
        "substring collision UID 50 must not skip APPEND: {log:?}"
    );
    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0);
    let rows = rows_for(&conn, LOCAL_RFC_ID);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, LOCAL_MESSAGE_ID);
    assert_eq!(rows[0].1.as_deref(), Some("Sent"));
    assert_eq!(rows[0].2, Some(SENT_UV));
    assert_eq!(
        rows[0].3,
        Some(51),
        "exact header match must bind newly appended UID 51 and ignore UID 50"
    );
    assert_eq!(
        rows_for(&conn, "x-local-sent@example.com-y").len(),
        1,
        "unrelated UID 50 stays intact"
    );
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists()
    );

    // Post-APPEND Unavailable (unselectable Sent after APPEND succeeds with rfc_message_id = NULL)
    // must still finish best-effort and prune outbox blobs so it never double-appends.
    let best_effort_outbox = OutboxId::new_v7();
    {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO pending_ops (
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
                rfc_message_id, outbox_id, op_type, payload, created_at_ms
             ) VALUES (?1, NULL, NULL, NULL, NULL, NULL, ?2, ?3, '', ?4)",
            rusqlite::params![
                harness.acct_id.as_str(),
                best_effort_outbox.as_str(),
                PendingOpType::AppendToSent.as_db_str(),
                Timestamp::now().as_millisecond()
            ],
        )
        .expect("seed best-effort append op");
        let eml_path = harness
            .paths
            .outbox_eml_path(&harness.acct_id, &best_effort_outbox);
        std::fs::create_dir_all(eml_path.parent().unwrap()).expect("outbox dir");
        std::fs::write(&eml_path, eml).expect("write eml");
    }
    harness.clear_ops_log();
    harness
        .imap
        .state
        .lock()
        .unwrap()
        .fail_select_folders
        .insert(String::from("Sent"));
    let _ = harness.sync_once().await;
    assert!(
        harness.ops_log().iter().any(|entry| entry == "APPEND Sent"),
        "best-effort append ran"
    );
    assert_eq!(
        pending_count(&harness.db()),
        0,
        "post-APPEND Unavailable still completes best-effort"
    );
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &best_effort_outbox)
            .exists(),
        "best-effort completion prunes outbox snapshot"
    );

    harness.finish().await;
}

#[tokio::test]
async fn append_collapses_bound_sent_duplicate_emitting_thread_merged_and_replaying_earlier_move() {
    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(
            SENT_UV,
            Some(SpecialUse::Sent),
            vec![mock_msg(
                55,
                Some(LOCAL_RFC_ID),
                "Local sent subject",
                false,
            )],
        ),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-bound-dup",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    let mut control_rx = harness
        .core
        .take_control_receiver()
        .await
        .expect("take control receiver");

    // Bound Sent row m2 already exists from initial sync in its own thread.
    let conn = harness.db();
    let m2_rows = rows_for(&conn, LOCAL_RFC_ID);
    assert_eq!(m2_rows.len(), 1);
    let m2_id = m2_rows[0].0.clone();
    let m2_tid: String = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE message_id = ?1",
            rusqlite::params![&m2_id],
            |r| r.get(0),
        )
        .unwrap();

    // Seed local Sent row m1 in a distinct thread with a blob dir, plus an earlier deferred
    // `move_to_trash` op on m2 (op_seq < append_op_seq).
    seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
    conn.execute(
        "UPDATE messages SET standard_folder = 'trash' WHERE message_id = ?1",
        rusqlite::params![&m2_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (
            account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
            rfc_message_id, op_type, payload, created_at_ms
         ) VALUES (?1, ?2, 'Sent', ?3, NULL, ?4, 'move_to_trash', '', ?5)",
        rusqlite::params![
            harness.acct_id.as_str(),
            &m2_id,
            SENT_UV,
            LOCAL_RFC_ID,
            Timestamp::now().as_millisecond()
        ],
    )
    .unwrap();
    drop(conn);

    let m1_parsed_id = MessageId::parse(LOCAL_MESSAGE_ID).unwrap();
    harness
        .paths
        .write_blob_atomic(&harness.acct_id, &m1_parsed_id, "loser-blob", b"data")
        .expect("write loser blob");

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    let _ = harness.sync_once().await;

    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry == "APPEND Sent"),
        "already-bound Sent copy must not append again: {log:?}"
    );
    assert!(
        log.iter().any(|entry| entry == "UID MOVE 55 Trash"),
        "earlier move op on m2 must survive collapse, rewind, and replay: {log:?}"
    );

    let mut saw_merge = false;
    while let Ok(ev) = control_rx.try_recv() {
        if let CoreEvent::ThreadMerged {
            surviving_thread_id,
            merged_thread_ids,
            ..
        } = ev
        {
            assert_eq!(surviving_thread_id.as_str(), m2_tid);
            assert_eq!(merged_thread_ids.len(), 1);
            assert_eq!(merged_thread_ids[0].as_str(), LOCAL_THREAD_ID);
            saw_merge = true;
        }
    }
    assert!(saw_merge, "finish_append must emit CoreEvent::ThreadMerged");

    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0);
    let rows = rows_for(&conn, LOCAL_RFC_ID);
    assert_eq!(rows.len(), 1, "duplicate rows collapsed into one");
    assert_eq!(rows[0].0, m2_id);
    assert_eq!(rows[0].1.as_deref(), Some("Trash"));
    assert_eq!(rows[0].4, StandardFolder::Trash.as_db_str());
    assert!(
        !harness
            .paths
            .blobs_dir()
            .join(harness.acct_id.as_str())
            .join(LOCAL_MESSAGE_ID)
            .exists(),
        "collapsed loser's blob directory must be purged"
    );
    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists()
    );

    harness.finish().await;
}

#[tokio::test]
async fn local_sent_triage_ops_defer_adopt_rebind_and_trigger_immediate_followup_replay() {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    // Boot paused so we can seed + triage cleanly, then switch to periodic sync (60s poll)
    // to verify `rebound_pending_ops` triggers the bounded immediate follow-up replay cycle.
    let mut harness = Harness::boot(
        "local-sent-triage-rebind",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let star_tid = ThreadId::new_v7();
    let star_mid = MessageId::new_v7();
    let trash_tid = ThreadId::new_v7();
    let trash_mid = MessageId::new_v7();
    let expunge_tid = ThreadId::new_v7();
    let expunge_mid = MessageId::new_v7();
    {
        let conn = harness.db();
        let now = Timestamp::now();
        for (tid, mid, rfc, subj) in [
            (&star_tid, &star_mid, "star-sent@example.com", "Star me"),
            (&trash_tid, &trash_mid, "trash-sent@example.com", "Trash me"),
            (
                &expunge_tid,
                &expunge_mid,
                "expunge-sent@example.com",
                "Expunge me",
            ),
        ] {
            conn.execute(
                "INSERT INTO threads (
                    thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                    is_unread, is_starred, message_count, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 'P', ?4, ?5, 0, 0, 1, ?5, ?5)",
                rusqlite::params![
                    tid.as_str(),
                    harness.acct_id.as_str(),
                    subj,
                    now.to_string(),
                    now.as_millisecond()
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (
                    message_id, account_id, thread_id, standard_folder, remote_folder_name,
                    uidvalidity, uid, rfc_message_id, from_name, from_address, subject, snippet,
                    received_at, received_at_ms, size_bytes, is_unread, is_starred,
                    has_attachments, body_state, created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, 'sent', NULL, NULL, NULL, ?4, 'Me', 'me@example.com', ?5, 'P',
                    ?6, ?7, 32, 0, 0, 0, 'Cached', ?7, ?7
                 )",
                rusqlite::params![
                    mid.as_str(),
                    harness.acct_id.as_str(),
                    tid.as_str(),
                    rfc,
                    subj,
                    now.to_string(),
                    now.as_millisecond()
                ],
            )
            .unwrap();
        }
    }

    // Apply triage before Sent sync (all ops start with NULL remote_folder/uidvalidity/uid).
    harness
        .triage(
            "star-sent@example.com",
            StandardFolder::Sent,
            ThreadTriageAction::SetStarred(true),
        )
        .await;
    harness
        .triage(
            "trash-sent@example.com",
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            "expunge-sent@example.com",
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            "expunge-sent@example.com",
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    // Provider auto-saves Sent copies for star_mid (UID 7) and trash_mid (UID 8).
    {
        let mut g = harness.imap.state.lock().unwrap();
        let sent = g.folders.get_mut("Sent").unwrap();
        sent.messages
            .push(mock_msg(7, Some("star-sent@example.com"), "Star me", false));
        sent.messages.push(mock_msg(
            8,
            Some("trash-sent@example.com"),
            "Trash me",
            false,
        ));
    }

    // Switch off Manual (60s poll interval) and trigger one manual sync:
    // Cycle 1 defers star+trash ops, cancels deleted-row (message_id IS NULL) ops, adopts both
    // rows preserving folder/flags, rebinds both ops, and sets `rebound_pending_ops = true`,
    // which immediately triggers follow-up Cycle 2 to replay UID STORE + UID MOVE!
    harness.set_interval(SyncInterval::Minutes5).await;
    harness
        .core
        .manual_sync(Some(harness.acct_id.clone()))
        .await
        .expect("manual sync");
    harness
        .wait(|s| s.connectivity == SyncConnectivity::Online && s.pending_ops_count == 0)
        .await;

    assert_eq!(
        harness.imap.state.lock().unwrap().session_opens,
        3,
        "boot sync + adoption sync + exactly one bounded immediate follow-up replay cycle"
    );
    let log = harness.ops_log();
    assert!(
        log.iter()
            .any(|entry| entry == "UID STORE 7 +FLAGS.SILENT (\\Flagged)"),
        "adopted local Sent star op must replay in immediate follow-up cycle: {log:?}"
    );
    assert!(
        log.iter().any(|entry| entry == "UID MOVE 8 Trash"),
        "adopted local Sent trash op must replay in immediate follow-up cycle: {log:?}"
    );

    let conn = harness.db();
    assert_eq!(pending_count(&conn), 0);
    let star_rows = rows_for(&conn, "star-sent@example.com");
    assert_eq!(star_rows.len(), 1);
    assert_eq!(
        star_rows[0].0,
        star_mid.as_str(),
        "adopted without duplication"
    );
    assert_eq!(star_rows[0].1.as_deref(), Some("Sent"));
    assert_eq!(star_rows[0].2, Some(SENT_UV));
    assert_eq!(star_rows[0].3, Some(7));
    assert!(star_rows[0].6, "star flag preserved and replayed");

    let trash_rows = rows_for(&conn, "trash-sent@example.com");
    assert_eq!(trash_rows.len(), 1);
    assert_eq!(
        trash_rows[0].0,
        trash_mid.as_str(),
        "trashed local Sent row adopted without duplication"
    );
    assert_eq!(trash_rows[0].1.as_deref(), Some("Trash"));
    assert_eq!(trash_rows[0].4, StandardFolder::Trash.as_db_str());

    harness.finish().await;
}

#[tokio::test]
async fn append_missing_search_preserves_bound_uid_and_blank_rfc_id_cancels() {
    let mut state = mock_state(Vec::new(), false);
    state.hide_header_search = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    let mut harness = Harness::boot(
        "append-missing-search-blank-rfc",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let blank_tid = ThreadId::new_v7();
    let blank_mid = MessageId::new_v7();
    {
        let conn = harness.db();
        seed_local_sent_row(&conn, &harness.acct_id, "Local sent body");
        conn.execute(
            "UPDATE messages SET remote_folder_name = 'Sent', uidvalidity = ?1, uid = 1 \
             WHERE message_id = ?2",
            rusqlite::params![SENT_UV, LOCAL_MESSAGE_ID],
        )
        .expect("bind local sent coordinates");

        // Blank/whitespace `rfc_message_id` cannot be rebound and must cancel cleanly.
        let now = Timestamp::now();
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'Blank', 'P', ?3, ?4, 0, 1, 1, ?4, ?4)",
            rusqlite::params![
                blank_tid.as_str(),
                harness.acct_id.as_str(),
                now.to_string(),
                now.as_millisecond()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder, remote_folder_name,
                uidvalidity, uid, rfc_message_id, from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes, is_unread, is_starred,
                has_attachments, body_state, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, 'sent', NULL, NULL, NULL, '   ', 'Me', 'me@example.com', 'Blank', 'P',
                ?4, ?5, 16, 0, 1, 0, 'Cached', ?5, ?5
             )",
            rusqlite::params![
                blank_mid.as_str(),
                harness.acct_id.as_str(),
                blank_tid.as_str(),
                now.to_string(),
                now.as_millisecond()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_ops (
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
                rfc_message_id, op_type, payload, created_at_ms
             ) VALUES (?1, ?2, NULL, NULL, NULL, '   ', 'set_starred', 'true', ?3)",
            rusqlite::params![
                harness.acct_id.as_str(),
                blank_mid.as_str(),
                now.as_millisecond()
            ],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            1,
            Some(LOCAL_RFC_ID),
            "Local sent subject",
            false,
        ));
    }

    let outbox_id = OutboxId::new_v7();
    let eml = b"From: me@example.com\r\nTo: to@example.com\r\nSubject: Local sent subject\r\nMessage-ID: <local-sent@example.com>\r\n\r\nBody\r\n";
    seed_pending_append(&harness, &outbox_id, Some(LOCAL_MESSAGE_ID), eml);

    let _ = harness.sync_once().await;

    let conn = harness.db();
    assert_eq!(
        pending_count(&conn),
        0,
        "append completes and blank-rfc op cancels instead of deferring forever"
    );
    let coords: (Option<String>, Option<u32>, Option<u32>) = conn
        .query_row(
            "SELECT remote_folder_name, uidvalidity, uid FROM messages WHERE message_id = ?1",
            rusqlite::params![LOCAL_MESSAGE_ID],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        coords,
        (Some(String::from("Sent")), Some(SENT_UV), Some(1)),
        "fallback UPDATE must never detach an already-bound Sent row when search returns empty"
    );

    harness.finish().await;
}
