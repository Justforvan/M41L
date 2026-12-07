//! Story 2.4 replay edge-case tests: offline queue counts, MissingCredentials wake,
//! expunged UIDs, lost MOVE response, UIDVALIDITY rotation, unresolved destinations,
//! deferred chained ops, missing mappings, server rejections, blob cleanup, and duplicate Message-IDs.

use super::replay::{
    Harness, INBOX_UV, fast_timing, log_index, mock_folder, mock_msg, mock_state, pending_count,
    rows_for,
};
use super::*;
use crate::domain::{ThreadId, ThreadTriageAction};

fn mock_inline_msg(uid: u32, rfc: &str, subject: &str) -> MockMessage {
    let raw = format!(
        "From: Alice <alice@example.com>\r\n\
         To: Bob <bob@example.com>\r\n\
         Subject: {subject}\r\n\
         Message-ID: <{rfc}>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/related; boundary=\"b1\"\r\n\r\n\
         --b1\r\n\
         Content-Type: text/html; charset=utf-8\r\n\r\n\
         <img src=\"cid:img1\">\r\n\
         --b1\r\n\
         Content-Type: image/png; name=\"dot.png\"\r\n\
         Content-ID: <img1>\r\n\
         Content-Disposition: inline; filename=\"dot.png\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n\
         iVBORw0KGgo=\r\n\
         --b1--\r\n"
    )
    .into_bytes();
    MockMessage {
        uid,
        internal_date_ms: Timestamp::now().as_millisecond(),
        size_bytes: raw.len() as u64,
        is_unread: false,
        is_starred: false,
        bodystructure: String::from("((\"TEXT\" \"HTML\") (\"IMAGE\" \"PNG\"))"),
        header_bytes: raw.clone(),
        rfc822_bytes: raw,
    }
}

#[tokio::test]
async fn offline_queue_counts_reemit_on_wake_without_sync_and_manual_pause_reports_count() {
    let state = mock_state(
        vec![
            mock_msg(10, Some("q1@example.com"), "Q1", true),
            mock_msg(11, Some("q2@example.com"), "Q2", true),
        ],
        true,
    );
    let mut h = Harness::boot(
        "replay-offline-counts",
        state,
        fast_timing(Duration::from_secs(30)),
        true,
    )
    .await;

    // Manual paused: each wake re-emits ManualPaused with the fresh count and never syncs.
    let opens_manual = h.imap.state.lock().unwrap().session_opens;
    h.triage(
        "q1@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused && s.pending_ops_count == 1)
        .await;
    h.triage(
        "q2@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused && s.pending_ops_count == 2)
        .await;
    assert_eq!(h.imap.state.lock().unwrap().session_opens, opens_manual);

    // Offline: open fails -> Offline with the real count; a wake in backoff re-emits Offline · 3.
    h.imap.state.lock().unwrap().fail_next_opens = 100;
    h.set_interval(SyncInterval::Minutes5).await;
    h.wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 2)
        .await;
    let opens_offline = h.imap.state.lock().unwrap().session_opens;
    h.triage(
        "q1@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    let st = h
        .wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 3)
        .await;
    assert!(!st.missing_credentials);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        h.imap.state.lock().unwrap().session_opens,
        opens_offline,
        "wake during backoff must not attempt a sync"
    );

    // Manual account post-failure Offline wait: WakePendingOps must re-emit Offline (not ManualPaused).
    h.set_interval(SyncInterval::Manual).await;
    h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused && s.pending_ops_count == 3)
        .await;
    h.core
        .manual_sync(Some(h.acct_id.clone()))
        .await
        .expect("manual sync");
    h.wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 3)
        .await;
    let opens_manual_err = h.imap.state.lock().unwrap().session_opens;
    h.triage(
        "q2@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    let st_manual_err = h
        .wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 4)
        .await;
    assert_eq!(st_manual_err.connectivity, SyncConnectivity::Offline);
    assert_eq!(
        h.imap.state.lock().unwrap().session_opens,
        opens_manual_err,
        "wake during Manual post-failure Offline wait must not sync or flip to ManualPaused"
    );
    h.finish().await;
}

#[tokio::test]
async fn replay_prunes_remotely_expunged_uids_without_stalling_later_ops() {
    let state = mock_state(
        vec![
            mock_msg(11, Some("a@example.com"), "A", false),
            mock_msg(12, Some("b@example.com"), "B", false),
            mock_msg(13, Some("c@example.com"), "C", false),
        ],
        true,
    );
    let mut h = Harness::boot(
        "replay-prune",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    h.triage(
        "a@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    h.triage(
        "b@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    h.triage(
        "c@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    let threads_before: i64 = h
        .db()
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    {
        // A and C were expunged elsewhere (C is not in Archive either).
        let mut g = h.imap.state.lock().unwrap();
        g.folders
            .get_mut("INBOX")
            .unwrap()
            .messages
            .retain(|m| m.uid == 12);
    }
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);

    let log = h.ops_log();
    assert!(
        log_index(&log, "UID STORE 12 +FLAGS.SILENT (\\Flagged)").is_some(),
        "{log:?}"
    );
    assert!(log_index(&log, "UID STORE 11").is_none());
    assert!(log_index(&log, "UID MOVE").is_none() && log_index(&log, "UID COPY").is_none());

    let conn = h.db();
    assert!(
        rows_for(&conn, "a@example.com").is_empty(),
        "flag op on missing UID prunes the row"
    );
    assert!(
        rows_for(&conn, "c@example.com").is_empty(),
        "move op missing in source and dest prunes"
    );
    assert!(
        rows_for(&conn, "b@example.com")[0].6,
        "later op still replayed"
    );
    let threads_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(threads_after, threads_before - 2, "empty threads pruned");
    assert_eq!(pending_count(&conn), 0);
    h.finish().await;
}

#[tokio::test]
async fn replay_after_lost_move_response_rebinds_without_duplicate() {
    let mut state = mock_state(
        vec![mock_msg(10, Some("crash@example.com"), "Crash", false)],
        true,
    );
    state.supports_move = true;
    state.fail_next_moves = 1;
    let mut h = Harness::boot(
        "replay-crash-move",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    let original_id = rows_for(&h.db(), "crash@example.com")[0].0.clone();
    h.triage(
        "crash@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    h.clear_ops_log();

    let (failed, _) = h.sync_once().await;
    assert_eq!(failed.connectivity, SyncConnectivity::Offline);
    assert_eq!(
        failed.pending_ops_count, 1,
        "op stays queued after a transport error"
    );

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert_eq!(
        log.iter().filter(|l| l.starts_with("UID MOVE")).count(),
        1,
        "re-run treats the destination hit as a completed move: {log:?}"
    );
    let rows = rows_for(&h.db(), "crash@example.com");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, original_id);
    assert_eq!(rows[0].1.as_deref(), Some("Archive"));
    assert_eq!(rows[0].3, Some(1));
    h.finish().await;
}

#[tokio::test]
async fn uidvalidity_rotation_cancels_stale_ops_and_rebinds_rows_by_message_id() {
    let state = mock_state(
        vec![
            mock_msg(10, Some("x@example.com"), "X", true),
            mock_msg(11, Some("y@example.com"), "Y", false),
            mock_msg(12, Some("z@example.com"), "Z", false),
        ],
        true,
    );
    let mut h = Harness::boot(
        "replay-uv-rotation",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    let conn = h.db();
    let x_id = rows_for(&conn, "x@example.com")[0].0.clone();
    let y_id = rows_for(&conn, "y@example.com")[0].0.clone();
    drop(conn);

    h.triage(
        "x@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.triage(
        "y@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    {
        let mut g = h.imap.state.lock().unwrap();
        g.folders.insert(
            String::from("INBOX"),
            mock_folder(
                INBOX_UV + 1,
                None,
                vec![
                    mock_msg(1, Some("x@example.com"), "X", true),
                    mock_msg(2, Some("y@example.com"), "Y", false),
                ],
            ),
        );
    }
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);

    let log = h.ops_log();
    assert!(
        log_index(&log, "UID STORE").is_none() && log_index(&log, "UID MOVE").is_none(),
        "zero remote mutation against a stale epoch: {log:?}"
    );

    let conn = h.db();
    let x = rows_for(&conn, "x@example.com");
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].0, x_id, "message_id preserved through rebind");
    assert_eq!((x[0].2, x[0].3), (Some(INBOX_UV + 1), Some(1)));
    assert!(x[0].5, "cancelled op converges to server flags");
    let y = rows_for(&conn, "y@example.com");
    assert_eq!(y.len(), 1);
    assert_eq!(y[0].0, y_id);
    assert_eq!(y[0].3, Some(2));
    assert_eq!(y[0].4, "inbox", "cancelled archive reverts to server truth");
    assert!(
        rows_for(&conn, "z@example.com").is_empty(),
        "unmatched detached row purged"
    );
    assert_eq!(pending_count(&conn), 0);
    h.finish().await;
}

#[tokio::test]
async fn unresolved_destination_rebinds_on_fetch_and_rows_without_message_id_are_replaced() {
    let mut state = mock_state(
        vec![
            mock_msg(10, Some("p@example.com"), "P", false),
            mock_msg(11, None, "NoMessageId", false),
        ],
        true,
    );
    state.supports_move = true;
    state.hide_header_search = true;
    let mut h = Harness::boot(
        "replay-unresolved",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    let conn = h.db();
    let p_id = rows_for(&conn, "p@example.com")[0].0.clone();
    let (q_id, q_tid): (String, String) = conn
        .query_row(
            "SELECT message_id, thread_id FROM messages WHERE subject = 'NoMessageId'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    drop(conn);

    h.triage(
        "p@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    h.core
        .triage_thread(
            &h.acct_id,
            &ThreadId::parse(&q_tid).unwrap(),
            StandardFolder::Inbox,
            ThreadTriageAction::ArchiveThreadInboxOnly,
        )
        .await
        .expect("triage no-message-id thread");
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);

    let conn = h.db();
    let p = rows_for(&conn, "p@example.com");
    assert_eq!(p.len(), 1, "no duplicate row");
    assert_eq!(
        p[0].0, p_id,
        "detached row rebound by rfc_message_id on Archive fetch"
    );
    assert_eq!(p[0].1.as_deref(), Some("Archive"));
    assert!(p[0].3.is_some());

    let q_rows: Vec<String> = conn
        .prepare("SELECT message_id FROM messages WHERE subject = 'NoMessageId'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        q_rows.len(),
        1,
        "exactly one row for the moved message without Message-ID"
    );
    assert_ne!(
        q_rows[0], q_id,
        "unresolvable row deleted, fresh row ingested from Archive"
    );
    h.finish().await;
}

#[tokio::test]
async fn missing_destination_mapping_cancels_op_and_reverts_local_folder() {
    let mut state = mock_state(vec![mock_msg(10, Some("s@example.com"), "S", false)], false);
    state.supports_move = true;
    let mut h = Harness::boot(
        "replay-missing-mapping",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    h.triage(
        "s@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    assert_eq!(rows_for(&h.db(), "s@example.com")[0].4, "archive");
    h.clear_ops_log();

    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(saw_update);
    assert!(log_index(&h.ops_log(), "UID MOVE").is_none());
    let rows = rows_for(&h.db(), "s@example.com");
    assert_eq!(rows[0].4, "inbox", "reverted to the folder mapped to INBOX");
    assert_eq!(rows[0].3, Some(10));
    h.finish().await;
}

#[tokio::test]
async fn replay_server_rejection_and_unselectable_source_cancel_without_stalling_queue() {
    let mut state = mock_state(
        vec![
            mock_msg(10, Some("rej@example.com"), "Rej", false),
            mock_msg(11, Some("ok@example.com"), "Ok", true),
        ],
        true,
    );
    state.supports_move = true;
    let mut h = Harness::boot(
        "replay-reject",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    // 1. Server rejects UID MOVE on first op: op cancels (folder reverts to inbox), second op still drains.
    h.triage(
        "rej@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    h.triage(
        "ok@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.imap.state.lock().unwrap().reject_next_moves = 1;
    h.clear_ops_log();

    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert_eq!(status.connectivity, SyncConnectivity::ManualPaused);
    assert!(saw_update);
    let conn = h.db();
    assert_eq!(
        rows_for(&conn, "rej@example.com")[0].4,
        "inbox",
        "rejected move reverted local folder"
    );
    assert!(
        !h.imap.state.lock().unwrap().folders["INBOX"]
            .messages
            .iter()
            .find(|m| m.uid == 11)
            .unwrap()
            .is_unread
    );

    // 2. Unselectable source folder cancels op without aborting queue.
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, NULL, 'DeletedFolder', 1, 99, NULL, 'set_read', 'true', 1)",
        rusqlite::params![h.acct_id.as_str()],
    )
    .unwrap();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert_eq!(status.connectivity, SyncConnectivity::ManualPaused);
    h.finish().await;
}

#[tokio::test]
async fn replay_blob_cleanup_removes_rebind_orphans_and_pruned_blobs_while_keeping_rebound_blob() {
    let mut state = mock_state(
        vec![
            mock_inline_msg(10, "blob-rebind@example.com", "RebindBlob"),
            mock_inline_msg(11, "blob-prune@example.com", "PruneBlob"),
        ],
        false,
    );
    state.supports_move = true;
    let mut h = Harness::boot(
        "replay-blobs",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    let conn = h.db();
    let rebind_id = rows_for(&conn, "blob-rebind@example.com")[0].0.clone();
    let prune_id = rows_for(&conn, "blob-prune@example.com")[0].0.clone();
    let acct_blobs_dir = h.paths.blobs_dir().join(h.acct_id.as_str());
    assert!(
        acct_blobs_dir.join(&rebind_id).is_dir(),
        "initial rebind blob dir exists"
    );
    assert!(
        acct_blobs_dir.join(&prune_id).is_dir(),
        "initial prune blob dir exists"
    );

    // Rotate UIDVALIDITY for rebind_id (new UID 77) while removing prune_id remotely, and queue a prune op.
    h.triage(
        "blob-prune@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    {
        let mut g = h.imap.state.lock().unwrap();
        let inbox = g.folders.get_mut("INBOX").unwrap();
        inbox.uidvalidity = 99;
        inbox.messages = vec![mock_inline_msg(77, "blob-rebind@example.com", "RebindBlob")];
    }

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(
        acct_blobs_dir.join(&rebind_id).is_dir(),
        "rebound message keeps original blob dir"
    );
    assert!(
        !acct_blobs_dir.join(&prune_id).exists(),
        "unrebound/pruned message blob dir removed"
    );
    let remaining_dirs: Vec<_> = std::fs::read_dir(&acct_blobs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        remaining_dirs,
        vec![rebind_id],
        "orphan parsed blob dir was purged after rebind"
    );
    h.finish().await;
}

#[tokio::test]
async fn missing_credentials_wake_reemits_offline_count_without_credential_retry() {
    let state = mock_state(
        vec![mock_msg(10, Some("mc@example.com"), "MC", true)],
        false,
    );
    let mut h = Harness::boot(
        "replay-missing-creds",
        state,
        fast_timing(Duration::from_secs(30)),
        false,
    )
    .await;

    // Delete IMAP credential and trigger a manual sync so worker pauses on MissingCredentials.
    h.creds
        .delete(&h.acct_id, crate::credentials::CredentialSlot::ImapPass)
        .expect("delete cred");
    h.core
        .manual_sync(Some(h.acct_id.clone()))
        .await
        .expect("manual sync");
    let paused = h
        .wait(|s| {
            s.connectivity == SyncConnectivity::Offline
                && s.missing_credentials
                && s.pending_ops_count == 0
        })
        .await;
    assert!(paused.missing_credentials);
    let opens_before = h.imap.state.lock().unwrap().session_opens;

    // Triage while credentials-paused -> WakePendingOps must re-emit Offline + missing_credentials + count 1.
    h.triage(
        "mc@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    let updated = h
        .wait(|s| {
            s.connectivity == SyncConnectivity::Offline
                && s.missing_credentials
                && s.pending_ops_count == 1
        })
        .await;
    assert_eq!(updated.pending_ops_count, 1);
    assert!(updated.missing_credentials);
    assert_eq!(h.imap.state.lock().unwrap().session_opens, opens_before);
    h.finish().await;
}

#[tokio::test]
async fn replay_rejected_flag_store_reverts_local_read_and_starred_flags() {
    let state = mock_state(
        vec![mock_msg(10, Some("rf@example.com"), "RejFlag", true)],
        false,
    );
    let mut h = Harness::boot(
        "replay-rej-flag",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    h.triage(
        "rf@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.triage(
        "rf@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await;
    {
        let conn = h.db();
        let row = &rows_for(&conn, "rf@example.com")[0];
        assert!(!row.5, "optimistically read");
        assert!(row.6, "optimistically starred");
    }

    h.imap.state.lock().unwrap().reject_next_stores = 2;
    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(saw_update, "flag revert emitted MailboxUpdated");

    let conn = h.db();
    let row = &rows_for(&conn, "rf@example.com")[0];
    assert!(row.5, "rejected SetRead reverted is_unread to true");
    assert!(!row.6, "rejected SetStarred reverted is_starred to false");
    h.finish().await;
}

#[tokio::test]
async fn replay_defers_chained_op_after_unresolved_move_until_fetch_rebinds() {
    let mut state = mock_state(
        vec![mock_msg(10, Some("def@example.com"), "DefChain", true)],
        true,
    );
    state.supports_move = true;
    state.hide_header_search = true;
    let mut h = Harness::boot(
        "replay-defer-chain",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    h.triage(
        "def@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    h.triage(
        "def@example.com",
        StandardFolder::Archive,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.clear_ops_log();

    // Sync 1: MOVE succeeds with unresolved dest UID -> SetRead is deferred (not cancelled), then Archive fetch rebinds its source_uid.
    let (status1, _) = h.sync_once().await;
    assert_eq!(
        status1.pending_ops_count, 1,
        "chained SetRead deferred and preserved across fetch"
    );
    let pending_uid: Option<u32> = h
        .db()
        .query_row("SELECT source_uid FROM pending_ops LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        pending_uid,
        Some(1),
        "Archive fetch rebound pending SetRead source_uid"
    );

    // Sync 2: deferred SetRead now replays remotely against Archive UID 1.
    h.clear_ops_log();
    let (status2, _) = h.sync_once().await;
    assert_eq!(status2.pending_ops_count, 0);
    assert!(
        !h.imap.state.lock().unwrap().folders["Archive"].messages[0].is_unread,
        "deferred SetRead replayed on Archive"
    );
    h.finish().await;
}

#[tokio::test]
async fn replay_resolve_dest_uid_skips_already_bound_duplicate_message_id() {
    let mut state = mock_state(
        vec![mock_msg(10, Some("dup@example.com"), "Dup", false)],
        true,
    );
    state.supports_move = true;
    state
        .folders
        .get_mut("Archive")
        .unwrap()
        .messages
        .push(mock_msg(5, Some("dup@example.com"), "Dup", false));
    let mut h = Harness::boot(
        "replay-dup-msgid",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    assert_eq!(rows_for(&h.db(), "dup@example.com").len(), 2);

    h.triage(
        "dup@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);

    let conn = h.db();
    let rows = rows_for(&conn, "dup@example.com");
    let mut uids: Vec<Option<u32>> = rows.iter().map(|r| r.3).collect();
    uids.sort();
    assert_eq!(
        uids,
        vec![Some(5), Some(6)],
        "existing Archive UID 5 preserved and moved row bound to new UID 6"
    );
    h.finish().await;
}
