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

fn seed_uidless_sent_row(
    harness: &Harness,
    tid: &ThreadId,
    mid: &MessageId,
    rfc: &str,
    subj: &str,
) {
    let conn = harness.db();
    let now = Timestamp::now();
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

#[tokio::test]
async fn expunge_local_sent_cancels_append_purges_outbox_and_expunges_immediate_remote_copy() {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-local-sent-immediate",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    // Case 1: uid-less local Sent with queued `append_to_sent` + `MoveToTrash` + `ExpungeFromTrash`.
    let t_append = ThreadId::new_v7();
    let m_append = MessageId::new_v7();
    let rfc_append = "Cancel-Append@Example.com";
    seed_uidless_sent_row(&harness, &t_append, &m_append, rfc_append, "Cancel append");
    let outbox_id = OutboxId::new_v7();
    {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO pending_ops (
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
                rfc_message_id, outbox_id, op_type, payload, created_at_ms
             ) VALUES (?1, ?2, NULL, NULL, NULL, ?3, ?4, 'append_to_sent', '', ?5)",
            rusqlite::params![
                harness.acct_id.as_str(),
                m_append.as_str(),
                rfc_append,
                outbox_id.as_str(),
                Timestamp::now().as_millisecond()
            ],
        )
        .unwrap();
    }
    let eml_path = harness.paths.outbox_eml_path(&harness.acct_id, &outbox_id);
    std::fs::create_dir_all(eml_path.parent().unwrap()).unwrap();
    std::fs::write(
        &eml_path,
        b"From: me@example.com\r\nSubject: Cancel append\r\nMessage-ID: <Cancel-Append@Example.com>\r\n\r\nBody\r\n",
    )
    .unwrap();

    harness
        .triage(
            rfc_append,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_append,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    assert!(
        !harness
            .paths
            .outbox_blob_dir(&harness.acct_id, &outbox_id)
            .exists(),
        "ExpungeFromTrash must purge cancelled append_to_sent outbox blobs"
    );
    {
        let conn = harness.db();
        let append_ops: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE op_type = 'append_to_sent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(append_ops, 0, "append_to_sent must be deleted on expunge");
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE account_id = ?1 AND standard_folder = 'sent' \
                   AND rfc_message_id_lower = 'cancel-append@example.com'",
                rusqlite::params![harness.acct_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstones, 1, "tombstone must be upserted on expunge");
    }

    // Sync while remote Sent has no copy: no APPEND, orphaned ops cancel, tombstone stays.
    let _ = harness.sync_once().await;
    let log = harness.ops_log();
    assert!(
        !log.iter().any(|entry| entry.starts_with("APPEND")),
        "cancelled append_to_sent must never upload: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE account_id = ?1 AND standard_folder = 'sent' \
                   AND rfc_message_id_lower = 'cancel-append@example.com'",
                rusqlite::params![harness.acct_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tombstones, 1,
            "tombstone must remain for late arrival when remote Sent lacks rfc_id"
        );
    }

    // Case 2 (immediate remote copy): UID 8 already in remote Sent before Step 3b.
    let t_imm = ThreadId::new_v7();
    let m_imm = MessageId::new_v7();
    let rfc_imm = "Immediate-Copy@Example.com";
    seed_uidless_sent_row(&harness, &t_imm, &m_imm, rfc_imm, "Immediate copy");
    harness
        .triage(
            rfc_imm,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_imm,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            8,
            Some("immediate-copy@example.com"),
            "Immediate copy",
            false,
        ));
    }

    let _ = harness.sync_once().await;
    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "UID MOVE 8 Trash"),
        "replay_one must resolve UID 8 in Sent and move it to Trash: {log:?}"
    );
    assert!(
        log.iter().any(|entry| entry.starts_with("UID EXPUNGE ")),
        "chained expunge must remove moved copy from Trash: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        assert!(rows_for(&conn, "immediate-copy@example.com").is_empty());
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE account_id = ?1 AND standard_folder = 'sent' \
                   AND rfc_message_id_lower = 'immediate-copy@example.com'",
                rusqlite::params![harness.acct_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstones, 0, "matched tombstone must be cleared on bind");
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    harness.finish().await;
}

#[tokio::test]
async fn expunge_local_sent_late_remote_copy_suppresses_cleans_inline_blobs_and_expunges_in_followup_cycle()
 {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-local-sent-late",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let rfc = "late-sent@example.com";
    seed_uidless_sent_row(&harness, &tid, &mid, rfc, "Late sent");

    harness
        .triage(rfc, StandardFolder::Sent, ThreadTriageAction::MoveToTrash)
        .await;
    harness
        .triage(
            rfc,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    // Cycle 1: remote Sent still empty -> orphaned ops cancel, tombstone persists.
    let _ = harness.sync_once().await;
    assert_eq!(pending_count(&harness.db()), 0);

    // Non-Sent (INBOX) copy with the same rfc_message_id ingests normally with zero ops
    // enqueued, leaving the Sent tombstone intact for the subsequent Sent copy.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            10,
            Some("LATE-SENT@EXAMPLE.COM"),
            "Late sent in inbox",
            true,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(
            pending_count(&conn),
            0,
            "INBOX ingest must enqueue zero ops"
        );
        let inbox_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE standard_folder = 'inbox' AND LOWER(rfc_message_id) = 'late-sent@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_rows, 1, "INBOX copy must stay inserted");
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'sent' AND rfc_message_id_lower = 'late-sent@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tombstones, 1,
            "INBOX ingest must not consume Sent tombstone"
        );
    }

    // Late provider auto-save arrives in Sent with mixed-case Message-ID and an inline cid: PNG.
    let header = concat!(
        "From: Me <me@example.com>\r\n",
        "To: to@example.com\r\n",
        "Subject: Late sent\r\n",
        "Message-ID: <LATE-SENT@EXAMPLE.COM>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/related; boundary=\"b1\"\r\n\r\n"
    );
    let full = format!(
        "{header}--b1\r\n\
         Content-Type: text/html; charset=utf-8\r\n\r\n\
         <p>Hi <img src=\"cid:logo@example.com\"></p>\r\n\
         --b1\r\n\
         Content-Type: image/png; name=\"logo.png\"\r\n\
         Content-Disposition: inline; filename=\"logo.png\"\r\n\
         Content-ID: <logo@example.com>\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\r\n\
         --b1--\r\n"
    );
    let now_ms = Timestamp::now().as_millisecond();
    let sample_parsed = crate::sync::ingest::parse_imap_message(
        &crate::sync::ingest::RawImapMessage {
            standard_folder: StandardFolder::Sent,
            remote_folder_name: String::from("Sent"),
            uidvalidity: SENT_UV,
            uid: 8,
            internal_date_ms: Some(now_ms),
            size_bytes: full.len() as u64,
            is_unread: false,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: full.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert!(
        sample_parsed
            .attachments
            .iter()
            .any(|att| att.blob_uuid.is_some()),
        "test fixture must exercise inline blob staging"
    );

    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders
            .get_mut("Sent")
            .unwrap()
            .messages
            .push(MockMessage {
                uid: 8,
                internal_date_ms: now_ms,
                size_bytes: full.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"HTML\")"),
                header_bytes: header.as_bytes().to_vec(),
                rfc822_bytes: full.into_bytes(),
            });
    }

    // Switch off Manual so `rebound_pending_ops = true` triggers the immediate follow-up cycle.
    let opens_before = harness.imap.state.lock().unwrap().session_opens;
    harness.set_interval(SyncInterval::Minutes5).await;
    harness
        .core
        .manual_sync(Some(harness.acct_id.clone()))
        .await
        .expect("manual sync");
    harness
        .wait(|s| s.connectivity == SyncConnectivity::Online && s.pending_ops_count == 0)
        .await;

    let opens_after = harness.imap.state.lock().unwrap().session_opens;
    assert_eq!(
        opens_after - opens_before,
        2,
        "tombstone intercept + exactly one bounded immediate follow-up replay cycle"
    );
    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "UID MOVE 8 Trash"),
        "follow-up cycle must move late Sent UID 8 to Trash: {log:?}"
    );
    assert!(
        log.iter().any(|entry| entry.starts_with("UID EXPUNGE ")),
        "follow-up cycle must expunge late Sent copy from Trash: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let sent_msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE standard_folder != 'inbox'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sent_msg_count, 0,
            "late Sent copy must never resurrect locally"
        );
        let inbox_msg_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE standard_folder = 'inbox'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            inbox_msg_count, 1,
            "unrelated INBOX copy must remain intact"
        );
        let tombstones: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombstones, 0, "consumed tombstone must be deleted");
    }
    let acct_blobs_dir = harness.paths.blobs_dir().join(harness.acct_id.as_str());
    let leftover_blob_dirs = if acct_blobs_dir.exists() {
        std::fs::read_dir(&acct_blobs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .count()
    } else {
        0
    };
    assert_eq!(
        leftover_blob_dirs, 0,
        "staged inline blobs for suppressed Sent copy must be cleaned"
    );
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    harness.finish().await;
}

#[tokio::test]
async fn expunge_local_sent_error_paths_unselectable_defers_transport_aborts_and_old_tombstones_prune()
 {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-local-sent-errors",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let rfc = "err-sent@example.com";
    seed_uidless_sent_row(&harness, &tid, &mid, rfc, "Err sent");
    harness
        .triage(rfc, StandardFolder::Sent, ThreadTriageAction::MoveToTrash)
        .await;
    harness
        .triage(
            rfc,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    // 1. Unselectable Sent defers both orphaned ops and preserves tombstone.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.insert(String::from("Sent"));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 2, "unselectable Sent must defer ops");
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'sent' AND rfc_message_id_lower = 'err-sent@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstones, 1);
    }

    // 1b. Late Sent tombstone interception after `deferred_sent_unselectable` in Step 3b deletes
    // stale orphaned NULL-coord ops so only the 2 concrete ops remain.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.clear();
        g.fail_next_selects.insert(String::from("Sent"), 2);
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            88,
            Some("err-sent@example.com"),
            "Err sent",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(
            pending_count(&conn),
            2,
            "tombstone interception must replace stale orphaned ops instead of stacking 4 ops"
        );
        let ops: Vec<_> = {
            let mut stmt = conn
                .prepare(
                    "SELECT op_type, source_remote_folder, expected_uidvalidity, source_uid \
                     FROM pending_ops ORDER BY op_seq ASC",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            ops,
            vec![
                (
                    String::from("move_to_trash"),
                    Some(String::from("Sent")),
                    Some(SENT_UV),
                    Some(88),
                ),
                (
                    String::from("expunge"),
                    Some(String::from("Sent")),
                    Some(SENT_UV),
                    Some(88),
                ),
            ]
        );
        assert!(rows_for(&conn, "err-sent@example.com").is_empty());
    }
    let _ = harness.sync_once().await;
    assert_eq!(pending_count(&harness.db()), 0);
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    // 2. Error from resolve_dest_uid aborts FIFO (a trailing valid op stays queued).
    let tid_fifo = ThreadId::new_v7();
    let mid_fifo = MessageId::new_v7();
    let rfc_fifo = "fifo-err@example.com";
    seed_uidless_sent_row(&harness, &tid_fifo, &mid_fifo, rfc_fifo, "Fifo err");
    harness
        .triage(
            rfc_fifo,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_fifo,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_header_search = true;
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            50,
            Some("trailing-fifo@example.com"),
            "Trailing",
            true,
        ));
    }
    {
        let conn = harness.db();
        let now = Timestamp::now().as_millisecond();
        conn.execute(
            "INSERT INTO pending_ops (
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
                rfc_message_id, op_type, payload, created_at_ms
             ) VALUES (?1, NULL, 'INBOX', 100, 50, 'trailing-fifo@example.com', 'expunge', '', ?2)",
            rusqlite::params![harness.acct_id.as_str(), now],
        )
        .unwrap();
    }
    let (conn_status, _) = harness.sync_once().await;
    assert_eq!(
        conn_status.connectivity,
        SyncConnectivity::Offline,
        "resolve_dest_uid error must abort replay cycle"
    );
    assert_eq!(
        pending_count(&harness.db()),
        3,
        "FIFO abort must leave both orphaned ops and the trailing op queued"
    );

    // 3. Tombstones older than 7 days are pruned during ingest and do not suppress Sent copies.
    {
        let conn = harness.db();
        conn.execute("DELETE FROM pending_ops", []).unwrap();
        let stale_ts = Timestamp::now().as_millisecond() - (7 * 86_400_000 + 60_000);
        conn.execute(
            "INSERT OR REPLACE INTO expunge_tombstones ( \
                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
             ) VALUES (?1, 'sent', 'stale-tombstone@example.com', ?2)",
            rusqlite::params![harness.acct_id.as_str(), stale_ts],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_header_search = false;
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            99,
            Some("stale-tombstone@example.com"),
            "Expired tombstone",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(
            rows_for(&conn, "stale-tombstone@example.com").len(),
            1,
            "tombstone older than 7 days must be pruned and not suppress ingest"
        );
        let stale_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE rfc_message_id_lower = 'stale-tombstone@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale_left, 0);
    }

    harness.finish().await;

    // 4. Unmapped Sent cancels orphaned Sent ops while keeping the tombstone for later arrival.
    let mut no_sent_state = mock_state(Vec::new(), false);
    no_sent_state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut unmapped = Harness::boot(
        "expunge-local-sent-unmapped",
        no_sent_state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    let tid_u = ThreadId::new_v7();
    let mid_u = MessageId::new_v7();
    let rfc_u = "unmapped-sent@example.com";
    seed_uidless_sent_row(&unmapped, &tid_u, &mid_u, rfc_u, "Unmapped sent");
    unmapped
        .triage(rfc_u, StandardFolder::Sent, ThreadTriageAction::MoveToTrash)
        .await;
    unmapped
        .triage(
            rfc_u,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    let _ = unmapped.sync_once().await;
    {
        let conn = unmapped.db();
        assert_eq!(
            pending_count(&conn),
            0,
            "unmapped Sent must cancel orphaned Sent ops"
        );
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE account_id = ?1 AND standard_folder = 'sent' \
                   AND rfc_message_id_lower = 'unmapped-sent@example.com'",
                rusqlite::params![unmapped.acct_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tombstones, 1,
            "unmapped Sent cancellation must keep the tombstone for late arrival"
        );
    }

    unmapped.finish().await;
}

#[allow(clippy::too_many_arguments)]
fn seed_detached_row(
    harness: &Harness,
    tid: &ThreadId,
    mid: &MessageId,
    standard_folder: StandardFolder,
    remote_folder_name: Option<&str>,
    uidvalidity: Option<u32>,
    rfc: Option<&str>,
    subj: &str,
) {
    let conn = harness.db();
    let now = Timestamp::now();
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
            ?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, 'Me', 'me@example.com', ?8, 'P',
            ?9, ?10, 32, 0, 0, 0, 'Cached', ?10, ?10
         )",
        rusqlite::params![
            mid.as_str(),
            harness.acct_id.as_str(),
            tid.as_str(),
            standard_folder.as_db_str(),
            remote_folder_name,
            uidvalidity,
            rfc,
            subj,
            now.to_string(),
            now.as_millisecond()
        ],
    )
    .unwrap();
}

fn mock_inline_png_msg(uid: u32, rfc_id: &str, subject: &str, now_ms: i64) -> MockMessage {
    let header = format!(
        "From: Me <me@example.com>\r\n\
         To: to@example.com\r\n\
         Subject: {subject}\r\n\
         Message-ID: <{rfc_id}>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/related; boundary=\"b1\"\r\n\r\n"
    );
    let full = format!(
        "{header}--b1\r\n\
         Content-Type: text/html; charset=utf-8\r\n\r\n\
         <p>Hi <img src=\"cid:logo@example.com\"></p>\r\n\
         --b1\r\n\
         Content-Type: image/png; name=\"logo.png\"\r\n\
         Content-Disposition: inline; filename=\"logo.png\"\r\n\
         Content-ID: <logo@example.com>\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\r\n\
         --b1--\r\n"
    );
    MockMessage {
        uid,
        internal_date_ms: now_ms,
        size_bytes: full.len() as u64,
        is_unread: false,
        is_starred: false,
        bodystructure: String::from("(\"TEXT\" \"HTML\")"),
        header_bytes: header.as_bytes().to_vec(),
        rfc822_bytes: full.into_bytes(),
    }
}

#[tokio::test]
async fn expunge_detached_sent_immediate_late_and_error_paths() {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-detached-sent",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;

    // Seed folder_mappings via an initial empty sync so ExpungeFromTrash sees mapped Sent/Trash.
    let _ = harness.sync_once().await;

    // A. Detached Sent `(Some("Sent"), Some(SENT_UV), None)` with UID 8 already in remote Sent.
    let t_imm = ThreadId::new_v7();
    let m_imm = MessageId::new_v7();
    let rfc_imm = "Detached-Sent-Imm@Example.com";
    seed_detached_row(
        &harness,
        &t_imm,
        &m_imm,
        StandardFolder::Sent,
        Some("Sent"),
        Some(SENT_UV),
        Some(rfc_imm),
        "Detached Sent A",
    );
    harness
        .triage(
            rfc_imm,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_imm,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let conn = harness.db();
        let sent_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE account_id = ?1 AND standard_folder = 'sent' \
                   AND rfc_message_id_lower = 'detached-sent-imm@example.com'",
                rusqlite::params![harness.acct_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sent_tomb, 1,
            "detached Sent expunge must write 'sent' tombstone"
        );
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            8,
            Some("detached-sent-imm@example.com"),
            "Detached Sent A",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    let log = harness.ops_log();
    assert!(
        log.iter().any(|entry| entry == "UID MOVE 8 Trash"),
        "detached Sent op must resolve UID 8 and move to Trash: {log:?}"
    );
    assert!(
        log.iter().any(|entry| entry.starts_with("UID EXPUNGE ")),
        "chained expunge must remove moved copy from Trash: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        assert!(rows_for(&conn, "detached-sent-imm@example.com").is_empty());
        let sent_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE rfc_message_id_lower = 'detached-sent-imm@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sent_tomb, 0,
            "matched 'sent' tombstone must be cleared on bind"
        );
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    // Blank RFC detached Sent cancels with zero tombstones.
    let t_blank = ThreadId::new_v7();
    let m_blank = MessageId::new_v7();
    seed_detached_row(
        &harness,
        &t_blank,
        &m_blank,
        StandardFolder::Sent,
        Some("Sent"),
        Some(SENT_UV),
        Some("   "),
        "Blank RFC Sent",
    );
    harness
        .core
        .triage_thread(
            &harness.acct_id,
            &t_blank,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await
        .unwrap();
    harness
        .core
        .triage_thread(
            &harness.acct_id,
            &t_blank,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .unwrap();
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(
            pending_count(&conn),
            0,
            "blank RFC detached Sent must cancel"
        );
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 0, "blank RFC must write zero tombstones");
    }

    // B. Detached Sent with late remote arrival (plus unselectable defer & transport FIFO abort).
    let t_late = ThreadId::new_v7();
    let m_late = MessageId::new_v7();
    let rfc_late = "Detached-Sent-Late@Example.com";
    seed_detached_row(
        &harness,
        &t_late,
        &m_late,
        StandardFolder::Sent,
        Some("Sent"),
        Some(SENT_UV),
        Some(rfc_late),
        "Detached Sent B",
    );
    harness
        .triage(
            rfc_late,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_late,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    // Unselectable Sent defers both detached Sent ops.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.insert(String::from("Sent"));
    }
    let _ = harness.sync_once().await;
    assert_eq!(
        pending_count(&harness.db()),
        2,
        "unselectable Sent must defer"
    );

    // Transport error during resolve_dest_uid aborts FIFO (leaving a trailing valid op queued).
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.clear();
        g.fail_header_search = true;
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            70,
            Some("trailing-detached-sent@example.com"),
            "Trailing",
            true,
        ));
    }
    let trailing_op_seq: i64 = {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO pending_ops ( \
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                rfc_message_id, op_type, payload, created_at_ms \
             ) VALUES (?1, NULL, 'INBOX', 100, 70, 'trailing-detached-sent@example.com', 'expunge', '', ?2)",
            rusqlite::params![harness.acct_id.as_str(), Timestamp::now().as_millisecond()],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let (status_err, _) = harness.sync_once().await;
    assert_eq!(status_err.connectivity, SyncConnectivity::Offline);
    assert_eq!(
        pending_count(&harness.db()),
        3,
        "transport error must abort FIFO and leave both detached Sent ops plus the trailing valid op queued"
    );
    {
        let conn = harness.db();
        conn.execute(
            "DELETE FROM pending_ops WHERE op_seq = ?1",
            rusqlite::params![trailing_op_seq],
        )
        .unwrap();
        let mut g = harness.imap.state.lock().unwrap();
        g.folders.get_mut("INBOX").unwrap().messages.clear();
    }

    // Step 3b Unresolved cancels ops while keeping 'sent' tombstone.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_header_search = false;
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let tombs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'sent' AND rfc_message_id_lower = 'detached-sent-late@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombs, 1, "Unresolved cancel must keep 'sent' tombstone");
    }

    // Late UID 9 arrives in Sent -> tombstone suppresses, enqueues MoveToTrash+Expunge, follow-up removes it.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            9,
            Some("DETACHED-SENT-LATE@EXAMPLE.COM"),
            "Detached Sent B",
            false,
        ));
    }
    let opens_before = harness.imap.state.lock().unwrap().session_opens;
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
        harness.imap.state.lock().unwrap().session_opens - opens_before,
        2,
        "tombstone intercept + one bounded follow-up cycle"
    );
    let log = harness.ops_log();
    assert!(log.iter().any(|e| e == "UID MOVE 9 Trash"), "{log:?}");
    assert!(log.iter().any(|e| e.starts_with("UID EXPUNGE ")), "{log:?}");
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        assert!(rows_for(&conn, "detached-sent-late@example.com").is_empty());
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 0);
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    harness.finish().await;
}

#[tokio::test]
async fn expunge_detached_trash_immediate_late_inline_blob_isolation_and_expiry() {
    use crate::domain::ThreadTriageAction;

    const TRASH_UV: u32 = 400;
    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(TRASH_UV, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-detached-trash",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    let _ = harness.sync_once().await;

    // A. Detached Trash `(Some("Trash"), Some(TRASH_UV), None)` with UID 22 already in remote Trash.
    // Pre-seed a 'sent' tombstone for the same rfc_message_id to verify Trash bind clears ONLY 'trash'.
    let t_imm = ThreadId::new_v7();
    let m_imm = MessageId::new_v7();
    let rfc_imm = "Detached-Trash-Imm@Example.com";
    seed_detached_row(
        &harness,
        &t_imm,
        &m_imm,
        StandardFolder::Trash,
        Some("Trash"),
        Some(TRASH_UV),
        Some(rfc_imm),
        "Detached Trash A",
    );
    {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO expunge_tombstones ( \
                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
             ) VALUES (?1, 'sent', 'detached-trash-imm@example.com', ?2)",
            rusqlite::params![harness.acct_id.as_str(), Timestamp::now().as_millisecond()],
        )
        .unwrap();
    }
    harness
        .triage(
            rfc_imm,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let conn = harness.db();
        let trash_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'trash' AND rfc_message_id_lower = 'detached-trash-imm@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash_tomb, 1);
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders.get_mut("Trash").unwrap().messages.push(mock_msg(
            22,
            Some("detached-trash-imm@example.com"),
            "Detached Trash A",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    let log = harness.ops_log();
    assert!(
        log.iter().any(|e| e == "UID EXPUNGE 22"),
        "detached Trash op must expunge UID 22: {log:?}"
    );
    assert!(
        !log.iter().any(|e| e.starts_with("UID MOVE ")),
        "Trash expunge must never issue UID MOVE: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let trash_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'trash' AND rfc_message_id_lower = 'detached-trash-imm@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sent_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'sent' AND rfc_message_id_lower = 'detached-trash-imm@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash_tomb, 0, "Trash bind must clear 'trash' tombstone");
        assert_eq!(
            sent_tomb, 1,
            "Trash bind must leave 'sent' tombstone intact"
        );
        conn.execute("DELETE FROM expunge_tombstones", []).unwrap();
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Trash"].messages.is_empty());
    }

    // B. Detached Trash `(Some("Trash"), None, None)` -> Step 3b Unresolved -> late arrival in Trash
    //    with inline cid: PNG; Sent/INBOX copies sharing rfc_message_id stay intact; 'sent' tombstone
    //    does not affect Trash.
    let t_late = ThreadId::new_v7();
    let m_late = MessageId::new_v7();
    let rfc_late = "late-trash@example.com";
    seed_detached_row(
        &harness,
        &t_late,
        &m_late,
        StandardFolder::Trash,
        Some("Trash"),
        None,
        Some(rfc_late),
        "Detached Trash B",
    );
    harness
        .triage(
            rfc_late,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    // Cycle 1: remote Trash empty -> Step 3b cancels op keeping 'trash' tombstone.
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let trash_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones \
                 WHERE standard_folder = 'trash' AND rfc_message_id_lower = 'late-trash@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash_tomb, 1);
    }

    // Isolation check 1: INBOX and Sent copies sharing `rfc_late` ingest normally without consuming
    // the 'trash' tombstone or enqueuing disposal ops.
    // Isolation check 2: a 'sent' tombstone for `sent-only-tomb@example.com` does not suppress a
    // Trash copy with the same rfc_message_id.
    {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO expunge_tombstones ( \
                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
             ) VALUES (?1, 'sent', 'sent-only-tomb@example.com', ?2)",
            rusqlite::params![harness.acct_id.as_str(), Timestamp::now().as_millisecond()],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            11,
            Some("LATE-TRASH@EXAMPLE.COM"),
            "Inbox copy",
            true,
        ));
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            12,
            Some("LATE-TRASH@EXAMPLE.COM"),
            "Sent copy",
            false,
        ));
        g.folders.get_mut("Trash").unwrap().messages.push(mock_msg(
            13,
            Some("SENT-ONLY-TOMB@EXAMPLE.COM"),
            "Trash unaffected by sent tombstone",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let inbox_sent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE standard_folder IN ('inbox', 'sent') \
                   AND LOWER(rfc_message_id) = 'late-trash@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_sent, 2, "INBOX and Sent copies must stay inserted");
        let trash_from_sent_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE standard_folder = 'trash' \
                   AND LOWER(rfc_message_id) = 'sent-only-tomb@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            trash_from_sent_tomb, 1,
            "'sent' tombstone must never suppress Trash ingest"
        );
        let both_tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            both_tombs, 2,
            "cross-folder ingests must not consume tombstones"
        );
    }

    // Late UID 22 with inline cid: PNG arrives in Trash -> tombstone suppresses, cleans inline
    // blob, enqueues Expunge ONLY, bounded follow-up expunges UID 22.
    let now_ms = Timestamp::now().as_millisecond();
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders
            .get_mut("Trash")
            .unwrap()
            .messages
            .push(mock_inline_png_msg(
                22,
                "LATE-TRASH@EXAMPLE.COM",
                "Detached Trash B",
                now_ms,
            ));
    }
    let opens_before = harness.imap.state.lock().unwrap().session_opens;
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
        harness.imap.state.lock().unwrap().session_opens - opens_before,
        2,
        "Trash tombstone intercept + one bounded follow-up cycle"
    );
    let log = harness.ops_log();
    assert!(
        log.iter().any(|e| e == "UID EXPUNGE 22"),
        "follow-up must expunge late Trash UID 22: {log:?}"
    );
    assert!(
        !log.iter().any(|e| e.starts_with("UID MOVE ")),
        "Trash tombstone hit must never enqueue MoveToTrash: {log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let trash_late_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE standard_folder = 'trash' AND LOWER(rfc_message_id) = 'late-trash@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            trash_late_rows, 0,
            "late Trash copy must not resurrect locally"
        );
        let inbox_sent_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE standard_folder IN ('inbox', 'sent') \
                   AND LOWER(rfc_message_id) = 'late-trash@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            inbox_sent_rows, 2,
            "unrelated INBOX and Sent copies sharing rfc_message_id must remain intact"
        );
        let trash_tomb: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones WHERE standard_folder = 'trash'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash_tomb, 0, "consumed 'trash' tombstone must be deleted");
    }
    let acct_blobs_dir = harness.paths.blobs_dir().join(harness.acct_id.as_str());
    let leftover_blob_dirs = if acct_blobs_dir.exists() {
        std::fs::read_dir(&acct_blobs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .count()
    } else {
        0
    };
    assert_eq!(
        leftover_blob_dirs, 0,
        "staged inline blob for suppressed Trash copy must be cleaned"
    );
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(
            !g.folders["Trash"].messages.iter().any(|m| m.uid == 22),
            "UID 22 must be expunged remotely"
        );
    }

    // C. Unselectable Trash defers -> Step 4 dedups stale Trash orphan op without touching a
    //    NULL-folder Sent op; >7d 'trash' tombstones prune.
    harness.set_interval(SyncInterval::Manual).await;
    let t_dedup = ThreadId::new_v7();
    let m_dedup = MessageId::new_v7();
    let rfc_dedup = "dedup-trash@example.com";
    seed_detached_row(
        &harness,
        &t_dedup,
        &m_dedup,
        StandardFolder::Trash,
        Some("Trash"),
        None,
        Some(rfc_dedup),
        "Dedup Trash",
    );
    harness
        .triage(
            rfc_dedup,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let conn = harness.db();
        // Also insert an unrelated NULL-folder Sent op for the same rfc_id + an expired >7d Trash tombstone.
        conn.execute(
            "INSERT INTO pending_ops ( \
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                rfc_message_id, op_type, payload, created_at_ms \
             ) VALUES (?1, NULL, NULL, NULL, NULL, ?2, 'move_to_trash', '', ?3)",
            rusqlite::params![
                harness.acct_id.as_str(),
                rfc_dedup,
                Timestamp::now().as_millisecond()
            ],
        )
        .unwrap();
        let stale_ts = Timestamp::now().as_millisecond() - (7 * 86_400_000 + 60_000);
        conn.execute(
            "INSERT INTO expunge_tombstones ( \
                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
             ) VALUES (?1, 'trash', 'stale-trash-tomb@example.com', ?2)",
            rusqlite::params![harness.acct_id.as_str(), stale_ts],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.insert(String::from("Sent"));
        g.fail_next_selects.insert(String::from("Trash"), 1);
        g.folders.get_mut("Trash").unwrap().messages.push(mock_msg(
            30,
            Some(rfc_dedup),
            "Dedup Trash",
            false,
        ));
        g.folders.get_mut("Trash").unwrap().messages.push(mock_msg(
            31,
            Some("stale-trash-tomb@example.com"),
            "Expired Trash Tombstone",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        let ops: Vec<(String, Option<String>, Option<u32>)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT op_type, source_remote_folder, source_uid \
                     FROM pending_ops ORDER BY op_seq ASC",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            ops,
            vec![
                (String::from("move_to_trash"), None, None),
                (
                    String::from("expunge"),
                    Some(String::from("Trash")),
                    Some(30)
                ),
            ],
            "Trash tombstone dedup must replace stale Trash orphan with single Expunge while leaving NULL-folder Sent op intact"
        );
        assert_eq!(
            rows_for(&conn, "stale-trash-tomb@example.com").len(),
            1,
            ">7d 'trash' tombstone must prune and not suppress ingest"
        );
    }

    // Follow-up cycle expunges UID 30 remotely while leaving the deferred NULL-folder Sent op.
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
    }
    let _ = harness.sync_once().await;
    let followup_log = harness.ops_log();
    assert!(
        followup_log.iter().any(|e| e == "UID EXPUNGE 30"),
        "follow-up cycle must expunge UID 30 remotely: {followup_log:?}"
    );
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(
            !g.folders["Trash"].messages.iter().any(|m| m.uid == 30),
            "UID 30 must be removed from remote Trash"
        );
    }
    {
        let conn = harness.db();
        assert_eq!(
            pending_count(&conn),
            1,
            "only the deferred NULL-folder Sent op should remain after Trash UID 30 expunges"
        );
    }

    harness.finish().await;
}

#[tokio::test]
async fn expunge_detached_inbox_resolves_moves_expunges_without_tombstones_and_cancels_unmapped() {
    use crate::domain::ThreadTriageAction;

    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(400, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-detached-inbox",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    let _ = harness.sync_once().await;

    // Seed detached INBOX row `(Some("INBOX"), None, None)` after UIDVALIDITY reset.
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let rfc = "detached-inbox@example.com";
    seed_detached_row(
        &harness,
        &tid,
        &mid,
        StandardFolder::Inbox,
        Some("INBOX"),
        None,
        Some(rfc),
        "Detached INBOX",
    );
    harness
        .triage(rfc, StandardFolder::Inbox, ThreadTriageAction::MoveToTrash)
        .await;
    harness
        .triage(
            rfc,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;

    {
        let conn = harness.db();
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            tombs, 0,
            "detached INBOX expunge must write zero tombstones"
        );

        // Seed same-RFC NULL-folder Sent op + 'sent'/'trash' tombstones + unmapped-folder op
        // to prove INBOX replay binds INBOX ops only and unmapped folder cancels cleanly.
        let now = Timestamp::now().as_millisecond();
        conn.execute(
            "INSERT INTO expunge_tombstones ( \
                account_id, standard_folder, rfc_message_id_lower, created_at_ms \
             ) VALUES (?1, 'sent', ?2, ?3), (?1, 'trash', ?2, ?3)",
            rusqlite::params![harness.acct_id.as_str(), rfc, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_ops ( \
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                rfc_message_id, op_type, payload, created_at_ms \
             ) VALUES \
                (?1, NULL, NULL, NULL, NULL, ?2, 'move_to_trash', '', ?3), \
                (?1, NULL, 'UnmappedCustom', NULL, NULL, 'unmapped@example.com', 'expunge', '', ?3)",
            rusqlite::params![harness.acct_id.as_str(), rfc, now],
        )
        .unwrap();
    }

    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.fail_select_folders.insert(String::from("Sent"));
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            50,
            Some("DETACHED-INBOX@EXAMPLE.COM"),
            "Detached INBOX",
            true,
        ));
    }

    let _ = harness.sync_once().await;
    let log = harness.ops_log();
    assert!(
        log.iter().any(|e| e == "UID MOVE 50 Trash"),
        "detached INBOX op must resolve UID 50 and move to Trash: {log:?}"
    );
    assert!(
        log.iter().any(|e| e.starts_with("UID EXPUNGE ")),
        "chained expunge must remove moved INBOX copy from Trash: {log:?}"
    );
    {
        let conn = harness.db();
        let remaining_ops: Vec<(String, Option<String>, Option<u32>)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT op_type, source_remote_folder, source_uid \
                     FROM pending_ops ORDER BY op_seq ASC",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            remaining_ops,
            vec![(String::from("move_to_trash"), None, None)],
            "INBOX ops must complete, unmapped op must cancel, and NULL-folder Sent op must stay untouched"
        );
        let tombs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM expunge_tombstones WHERE rfc_message_id_lower = ?1",
                rusqlite::params![rfc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tombs, 2,
            "detached INBOX replay must leave 'sent' and 'trash' tombstones untouched"
        );
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["INBOX"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    // Lowercase "inbox" detached ops also canonical-match INBOX through replay_one.
    {
        let conn = harness.db();
        conn.execute("DELETE FROM pending_ops", []).unwrap();
        let now = Timestamp::now().as_millisecond();
        conn.execute(
            "INSERT INTO pending_ops ( \
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                rfc_message_id, op_type, payload, created_at_ms \
             ) VALUES \
                (?1, NULL, 'inbox', NULL, NULL, 'lower-inbox@example.com', 'move_to_trash', '', ?2), \
                (?1, NULL, 'inbox', NULL, NULL, 'lower-inbox@example.com', 'expunge', '', ?2)",
            rusqlite::params![harness.acct_id.as_str(), now],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            51,
            Some("LOWER-INBOX@EXAMPLE.COM"),
            "Lowercase INBOX",
            true,
        ));
    }
    let _ = harness.sync_once().await;
    let lower_log = harness.ops_log();
    assert!(
        lower_log.iter().any(|e| e == "UID MOVE 51 Trash"),
        "lowercase 'inbox' detached op must resolve UID 51 and move to Trash: {lower_log:?}"
    );
    assert!(
        lower_log.iter().any(|e| e.starts_with("UID EXPUNGE ")),
        "chained expunge must remove UID 51 copy from Trash: {lower_log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["INBOX"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    harness.finish().await;
}

#[tokio::test]
async fn expunge_edge_cases_sent_dedup_unresolved_move_tombstone_and_fifo_rewind() {
    use crate::domain::ThreadTriageAction;

    const TRASH_UV: u32 = 400;
    let mut state = mock_state(Vec::new(), false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Sent"),
        mock_folder(SENT_UV, Some(SpecialUse::Sent), Vec::new()),
    );
    state.folders.insert(
        String::from("Trash"),
        mock_folder(TRASH_UV, Some(SpecialUse::Trash), Vec::new()),
    );
    let mut harness = Harness::boot(
        "expunge-edge-cases",
        state,
        fast_timing(Duration::from_millis(50)),
        true,
    )
    .await;
    let _ = harness.sync_once().await;

    // (a) 'sent' tombstone interception dedups stale detached Sent ops while keeping a
    //     coexisting Trash orphan op for the same rfc_message_id intact.
    let t_dedup = ThreadId::new_v7();
    let m_dedup = MessageId::new_v7();
    let rfc_dedup = "sent-dedup-keep-trash@example.com";
    seed_detached_row(
        &harness,
        &t_dedup,
        &m_dedup,
        StandardFolder::Sent,
        Some("Sent"),
        Some(SENT_UV),
        Some(rfc_dedup),
        "Sent dedup",
    );
    harness
        .triage(
            rfc_dedup,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_dedup,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let conn = harness.db();
        conn.execute(
            "INSERT INTO pending_ops ( \
                account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid, \
                rfc_message_id, op_type, payload, created_at_ms \
             ) VALUES (?1, NULL, 'Trash', ?2, NULL, ?3, 'expunge', '', ?4)",
            rusqlite::params![
                harness.acct_id.as_str(),
                TRASH_UV,
                rfc_dedup,
                Timestamp::now().as_millisecond()
            ],
        )
        .unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.insert(String::from("Trash"));
        g.fail_next_selects.insert(String::from("Sent"), 2);
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            40,
            Some("SENT-DEDUP-KEEP-TRASH@EXAMPLE.COM"),
            "Sent dedup",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    {
        let conn = harness.db();
        let ops: Vec<(String, Option<String>, Option<u32>)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT op_type, source_remote_folder, source_uid \
                     FROM pending_ops ORDER BY op_seq ASC",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            ops,
            vec![
                (String::from("expunge"), Some(String::from("Trash")), None),
                (
                    String::from("move_to_trash"),
                    Some(String::from("Sent")),
                    Some(40)
                ),
                (
                    String::from("expunge"),
                    Some(String::from("Sent")),
                    Some(40)
                ),
            ],
            "Sent tombstone dedup must replace detached Sent ops while leaving coexisting Trash orphan op intact"
        );
        conn.execute("DELETE FROM pending_ops", []).unwrap();
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.fail_select_folders.clear();
        g.fail_next_selects.clear();
        g.folders.get_mut("Sent").unwrap().messages.clear();
    }

    // (c) FIFO rewind: op 1 (MoveToTrash) defers via fail_next_selects while op 2 (Expunge)
    //     resolves Sent UID 18 -> replay_one rewinds so UID MOVE executes strictly before UID EXPUNGE.
    let t_fifo = ThreadId::new_v7();
    let m_fifo = MessageId::new_v7();
    let rfc_fifo = "fifo-rewind-sent@example.com";
    seed_detached_row(
        &harness,
        &t_fifo,
        &m_fifo,
        StandardFolder::Sent,
        Some("Sent"),
        Some(SENT_UV),
        Some(rfc_fifo),
        "FIFO rewind",
    );
    harness
        .triage(
            rfc_fifo,
            StandardFolder::Sent,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_fifo,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.fail_next_selects.insert(String::from("Sent"), 1);
        g.folders.get_mut("Sent").unwrap().messages.push(mock_msg(
            18,
            Some("FIFO-REWIND-SENT@EXAMPLE.COM"),
            "FIFO rewind",
            false,
        ));
    }
    let _ = harness.sync_once().await;
    let fifo_log = harness.ops_log();
    let move_pos = fifo_log
        .iter()
        .position(|e| e == "UID MOVE 18 Trash")
        .unwrap_or_else(|| panic!("expected UID MOVE 18 Trash in {fifo_log:?}"));
    let expunge_pos = fifo_log
        .iter()
        .position(|e| e.starts_with("UID EXPUNGE "))
        .unwrap_or_else(|| panic!("expected UID EXPUNGE in {fifo_log:?}"));
    assert!(
        move_pos < expunge_pos,
        "FIFO rewind must run UID MOVE before UID EXPUNGE: {fifo_log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 0);
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["Sent"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    // (b) Offline MoveToTrash -> ExpungeFromTrash on a bound INBOX message with
    //     `hide_header_search = true`: confirm_move detaches the chained expunge onto Trash and
    //     upserts a 'trash' tombstone, Step 4 suppresses resurrection and enqueues concrete
    //     Expunge, and the bounded follow-up cycle expunges the remote Trash copy.
    let rfc_hide = "move-unresolved-expunge@example.com";
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.folders.get_mut("INBOX").unwrap().messages.push(mock_msg(
            60,
            Some(rfc_hide),
            "Unresolved move then expunge",
            true,
        ));
    }
    let _ = harness.sync_once().await;
    assert_eq!(rows_for(&harness.db(), rfc_hide).len(), 1);

    harness
        .triage(
            rfc_hide,
            StandardFolder::Inbox,
            ThreadTriageAction::MoveToTrash,
        )
        .await;
    harness
        .triage(
            rfc_hide,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await;
    {
        let conn = harness.db();
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            tombs, 0,
            "bound row expunge must not write a tombstone before confirm_move detaches it"
        );
    }
    {
        let mut g = harness.imap.state.lock().unwrap();
        g.ops_log.clear();
        g.hide_header_search = true;
    }
    let opens_before = harness.imap.state.lock().unwrap().session_opens;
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
        harness.imap.state.lock().unwrap().session_opens - opens_before,
        2,
        "unresolved move + Trash tombstone intercept + one bounded follow-up expunge cycle"
    );
    let hide_log = harness.ops_log();
    assert!(
        hide_log.iter().any(|e| e == "UID MOVE 60 Trash"),
        "MoveToTrash must move UID 60 to Trash: {hide_log:?}"
    );
    assert!(
        hide_log.iter().any(|e| e.starts_with("UID EXPUNGE ")),
        "follow-up cycle must expunge the suppressed Trash copy: {hide_log:?}"
    );
    {
        let conn = harness.db();
        assert_eq!(pending_count(&conn), 0);
        assert!(
            rows_for(&conn, rfc_hide).is_empty(),
            "Trash copy must never resurrect locally"
        );
        let tombs: i64 = conn
            .query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombs, 0, "consumed 'trash' tombstone must be deleted");
    }
    {
        let g = harness.imap.state.lock().unwrap();
        assert!(g.folders["INBOX"].messages.is_empty());
        assert!(g.folders["Trash"].messages.is_empty());
    }

    harness.finish().await;
}
