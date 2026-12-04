//! Story 2.4 end-to-end replay tests through `CoreHandle::triage_thread` + `SyncSupervisor`
//! against the mock IMAP backend: FIFO drain, chained ops, MOVE/COPY fallbacks, expunged UIDs,
//! crash-safe moves, UIDVALIDITY rotation, unresolved destinations, and pending counts.

use super::*;
use crate::domain::{ThreadTriageAction, ThreadId};
use crate::net::imap_quoted_message_id;

const INBOX_UV: u32 = 100;
const ARCHIVE_UV: u32 = 200;

fn mock_msg(uid: u32, rfc: Option<&str>, subject: &str, unread: bool) -> MockMessage {
    let now_ms = Timestamp::now().as_millisecond();
    let mid = rfc
        .map(|r| format!("Message-ID: <{r}>\r\n"))
        .unwrap_or_default();
    let header = format!("From: a@example.com\r\nSubject: {subject}\r\n{mid}\r\n");
    let full = format!("{header}Body\r\n");
    MockMessage {
        uid,
        internal_date_ms: now_ms - 10_000,
        size_bytes: full.len() as u64,
        is_unread: unread,
        is_starred: false,
        bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
        header_bytes: header.into_bytes(),
        rfc822_bytes: full.into_bytes(),
    }
}

fn mock_folder(uidvalidity: u32, special_use: Option<SpecialUse>, messages: Vec<MockMessage>) -> MockFolder {
    MockFolder {
        uidvalidity,
        special_use,
        messages,
    }
}

/// INBOX (`INBOX_UV`) with `inbox` messages plus an empty `Archive` (`ARCHIVE_UV`) when `with_archive`.
fn mock_state(inbox: Vec<MockMessage>, with_archive: bool) -> MockImapState {
    let mut state = MockImapState::default();
    state
        .folders
        .insert(String::from("INBOX"), mock_folder(INBOX_UV, None, inbox));
    if with_archive {
        state.folders.insert(
            String::from("Archive"),
            mock_folder(ARCHIVE_UV, Some(SpecialUse::Archive), Vec::new()),
        );
    }
    state
}

fn fast_timing(initial_backoff: Duration) -> SyncTimingConfig {
    SyncTimingConfig {
        initial_backoff,
        max_backoff: initial_backoff * 2,
        max_idle_cycle: Duration::from_secs(60),
        poll_override: Some(Duration::from_secs(60)),
    }
}

struct Harness {
    root: PathBuf,
    paths: AppPaths,
    creds: Arc<InMemoryCredentialStore>,
    imap: Arc<MockImapBackend>,
    core: CoreHandle,
    acct_id: AccountId,
    refresh_rx: tokio::sync::broadcast::Receiver<RefreshSignal>,
}

impl Harness {
    /// Boots a core, adds one account, waits for its initial sync, and (when `manual`) pauses it.
    async fn boot(tag: &str, state: MockImapState, timing: SyncTimingConfig, manual: bool) -> Self {
        let (root, paths) = temp_paths(tag);
        let creds = Arc::new(InMemoryCredentialStore::default());
        let imap = Arc::new(MockImapBackend::new(state));
        let core = boot_core(&paths, &creds, &imap, timing).await;
        let mut refresh_rx = core.subscribe_refresh();
        let acct_id = core
            .add_account(sample_add_request())
            .await
            .expect("add account")
            .account_id;
        wait_status(&mut refresh_rx, &acct_id, |s| {
            s.connectivity == SyncConnectivity::Online && s.initial_sync_completed
        })
        .await;
        let mut h = Self {
            root,
            paths,
            creds,
            imap,
            core,
            acct_id,
            refresh_rx,
        };
        if manual {
            h.set_interval(SyncInterval::Manual).await;
            h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused).await;
        }
        h
    }

    async fn set_interval(&self, sync_interval: SyncInterval) {
        self.core
            .update_account_preferences(
                &self.acct_id,
                AccountPreferenceUpdate::SetSyncInterval { sync_interval },
            )
            .await
            .expect("set sync interval");
    }

    async fn wait(&mut self, pred: impl Fn(&crate::domain::SyncStatus) -> bool) -> crate::domain::SyncStatus {
        wait_status(&mut self.refresh_rx, &self.acct_id, pred).await
    }

    fn thread_of(&self, rfc: &str) -> ThreadId {
        let conn = SyncConnection::open(self.paths.db_path()).expect("open db");
        let raw: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = ?1",
                rusqlite::params![rfc],
                |r| r.get(0),
            )
            .expect("thread for rfc id");
        ThreadId::parse(&raw).expect("thread id")
    }

    async fn triage(&self, rfc: &str, folder: StandardFolder, action: ThreadTriageAction) {
        let tid = self.thread_of(rfc);
        let outcome = self
            .core
            .triage_thread(&self.acct_id, &tid, folder, action)
            .await
            .expect("triage");
        assert!(outcome.enqueued_ops > 0, "triage must enqueue a pending op");
    }

    /// Manual sync on a `Manual` account; returns the final post-cycle status and whether a
    /// `MailboxUpdated` arrived during the cycle.
    async fn sync_once(&mut self) -> (crate::domain::SyncStatus, bool) {
        self.core
            .manual_sync(Some(self.acct_id.clone()))
            .await
            .expect("manual sync");
        let acct = self.acct_id.clone();
        let mut saw_syncing = false;
        let mut saw_update = false;
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match self.refresh_rx.recv().await {
                    Ok(RefreshSignal::MailboxUpdated(id)) if id == acct => saw_update = true,
                    Ok(RefreshSignal::SyncStatusChanged(st)) if st.account_id == acct => {
                        if st.connectivity == SyncConnectivity::Syncing {
                            saw_syncing = true;
                        } else if saw_syncing {
                            return st;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("manual sync cycle finishes");
        (status, saw_update)
    }

    fn ops_log(&self) -> Vec<String> {
        self.imap.state.lock().unwrap().ops_log.clone()
    }

    fn clear_ops_log(&self) {
        self.imap.state.lock().unwrap().ops_log.clear();
    }

    fn db(&self) -> SyncConnection {
        SyncConnection::open(self.paths.db_path()).expect("open db")
    }

    async fn finish(self) {
        self.core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn boot_core(
    paths: &AppPaths,
    creds: &Arc<InMemoryCredentialStore>,
    imap: &Arc<MockImapBackend>,
    timing: SyncTimingConfig,
) -> CoreHandle {
    CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        Arc::clone(creds) as Arc<dyn CredentialStore>,
        Arc::clone(imap) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core")
}

async fn wait_status(
    rx: &mut tokio::sync::broadcast::Receiver<RefreshSignal>,
    acct: &AccountId,
    pred: impl Fn(&crate::domain::SyncStatus) -> bool,
) -> crate::domain::SyncStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = rx.recv().await
                && &st.account_id == acct
                && pred(&st)
            {
                return st;
            }
        }
    })
    .await
    .expect("expected SyncStatusChanged")
}

/// `(message_id, remote_folder_name, uidvalidity, uid, standard_folder, is_unread, is_starred)`.
type MsgRow = (String, Option<String>, Option<u32>, Option<u32>, String, bool, bool);

fn rows_for(conn: &SyncConnection, rfc: &str) -> Vec<MsgRow> {
    conn.prepare(
        "SELECT message_id, remote_folder_name, uidvalidity, uid, standard_folder, is_unread, is_starred \
         FROM messages WHERE rfc_message_id = ?1",
    )
    .unwrap()
    .query_map(rusqlite::params![rfc], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get::<_, i64>(5)? != 0,
            r.get::<_, i64>(6)? != 0,
        ))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn pending_count(conn: &SyncConnection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM pending_ops", [], |r| r.get(0))
        .unwrap()
}

fn log_index(log: &[String], needle: &str) -> Option<usize> {
    log.iter().position(|l| l.starts_with(needle))
}

#[test]
fn imap_quoted_message_id_escapes_and_rejects_unsafe_values() {
    assert_eq!(
        imap_quoted_message_id("a@example.com").as_deref(),
        Some("\"<a@example.com>\"")
    );
    assert_eq!(
        imap_quoted_message_id("we\"ird\\id@x").as_deref(),
        Some("\"<we\\\"ird\\\\id@x>\"")
    );
    assert_eq!(imap_quoted_message_id("a\r\nb@x"), None);
    assert_eq!(imap_quoted_message_id("a\0b@x"), None);
    assert_eq!(imap_quoted_message_id("caf\u{e9}@x"), None);
    assert_eq!(imap_quoted_message_id(""), None);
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
    let mut h = Harness::boot("replay-offline-counts", state, fast_timing(Duration::from_secs(30)), true).await;

    // Manual paused: each wake re-emits ManualPaused with the fresh count and never syncs.
    let opens_manual = h.imap.state.lock().unwrap().session_opens;
    h.triage("q1@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true))
        .await;
    h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused && s.pending_ops_count == 1)
        .await;
    h.triage("q2@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true))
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
    h.triage("q1@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true))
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
    h.core.manual_sync(Some(h.acct_id.clone())).await.expect("manual sync");
    h.wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 3)
        .await;
    let opens_manual_err = h.imap.state.lock().unwrap().session_opens;
    h.triage("q2@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true))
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
async fn replay_uid_move_rebinds_row_and_chained_flag_inherits_destination_uid() {
    let mut state = mock_state(vec![mock_msg(10, Some("m10@example.com"), "Move", true)], true);
    state.supports_move = true;
    state.supports_uidplus = true;
    let mut h = Harness::boot("replay-move-chain", state, fast_timing(Duration::from_millis(30)), true).await;
    let original_id = rows_for(&h.db(), "m10@example.com")[0].0.clone();

    h.triage("m10@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
        .await;
    h.triage("m10@example.com", StandardFolder::Archive, ThreadTriageAction::SetRead(true))
        .await;
    h.wait(|s| s.pending_ops_count == 2).await;
    h.clear_ops_log();

    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(saw_update, "replay must emit MailboxUpdated");

    let log = h.ops_log();
    let mv = log_index(&log, "UID MOVE 10 Archive").expect("UID MOVE issued");
    let store = log_index(&log, "UID STORE 1 +FLAGS.SILENT (\\Seen)").expect("chained STORE on new UID");
    assert!(mv < store, "ops replay in op_seq order: {log:?}");
    let first_fetch_examine = log_index(&log, "EXAMINE INBOX").expect("fetch phase");
    assert!(store < first_fetch_examine, "replay runs before the fetch loop: {log:?}");

    let conn = h.db();
    let rows = rows_for(&conn, "m10@example.com");
    assert_eq!(rows.len(), 1, "no duplicate row after move + Archive fetch");
    let (id, remote, uv, uid, folder, unread, _) = rows[0].clone();
    assert_eq!(id, original_id, "message_id preserved");
    assert_eq!(remote.as_deref(), Some("Archive"));
    assert_eq!(uv, Some(ARCHIVE_UV));
    assert_eq!(uid, Some(1));
    assert_eq!(folder, "archive");
    assert!(!unread);
    assert_eq!(pending_count(&conn), 0);
    {
        let g = h.imap.state.lock().unwrap();
        assert!(g.folders["INBOX"].messages.is_empty());
        assert!(!g.folders["Archive"].messages[0].is_unread, "\\Seen stored remotely");
    }
    h.finish().await;
}

#[tokio::test]
async fn replay_copy_fallback_expunges_only_with_uidplus() {
    for uidplus in [true, false] {
        let mut state = mock_state(vec![mock_msg(10, Some("c10@example.com"), "Copy", false)], true);
        state.supports_move = false;
        state.supports_uidplus = uidplus;
        let tag = if uidplus { "replay-copy-uidplus" } else { "replay-copy-plain" };
        let mut h = Harness::boot(tag, state, fast_timing(Duration::from_millis(30)), true).await;
        h.triage("c10@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
            .await;
        h.clear_ops_log();
        let (status, _) = h.sync_once().await;
        assert_eq!(status.pending_ops_count, 0);

        let log = h.ops_log();
        let copy = log_index(&log, "UID COPY 10 Archive").expect("UID COPY");
        let del = log_index(&log, "UID STORE 10 +FLAGS.SILENT (\\Deleted)").expect("STORE \\Deleted");
        assert!(copy < del);
        assert!(log_index(&log, "UID MOVE").is_none());
        assert_eq!(log_index(&log, "UID EXPUNGE 10").is_some(), uidplus, "{log:?}");
        assert!(!log.iter().any(|l| l == "EXPUNGE"), "never a plain EXPUNGE");

        let rows = rows_for(&h.db(), "c10@example.com");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.as_deref(), Some("Archive"));
        assert_eq!(rows[0].3, Some(1));
        h.finish().await;
    }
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
    let mut h = Harness::boot("replay-prune", state, fast_timing(Duration::from_millis(30)), true).await;
    h.triage("a@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true))
        .await;
    h.triage("b@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true))
        .await;
    h.triage("c@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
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
    assert!(log_index(&log, "UID STORE 12 +FLAGS.SILENT (\\Flagged)").is_some(), "{log:?}");
    assert!(log_index(&log, "UID STORE 11").is_none());
    assert!(log_index(&log, "UID MOVE").is_none() && log_index(&log, "UID COPY").is_none());

    let conn = h.db();
    assert!(rows_for(&conn, "a@example.com").is_empty(), "flag op on missing UID prunes the row");
    assert!(rows_for(&conn, "c@example.com").is_empty(), "move op missing in source and dest prunes");
    assert!(rows_for(&conn, "b@example.com")[0].6, "later op still replayed");
    let threads_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(threads_after, threads_before - 2, "empty threads pruned");
    assert_eq!(pending_count(&conn), 0);
    h.finish().await;
}

#[tokio::test]
async fn replay_after_lost_move_response_rebinds_without_duplicate() {
    let mut state = mock_state(vec![mock_msg(10, Some("crash@example.com"), "Crash", false)], true);
    state.supports_move = true;
    state.fail_next_moves = 1;
    let mut h = Harness::boot("replay-crash-move", state, fast_timing(Duration::from_millis(30)), true).await;
    let original_id = rows_for(&h.db(), "crash@example.com")[0].0.clone();
    h.triage("crash@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
        .await;
    h.clear_ops_log();

    let (failed, _) = h.sync_once().await;
    assert_eq!(failed.connectivity, SyncConnectivity::Offline);
    assert_eq!(failed.pending_ops_count, 1, "op stays queued after a transport error");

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
    let mut h = Harness::boot("replay-uv-rotation", state, fast_timing(Duration::from_millis(30)), true).await;
    let conn = h.db();
    let x_id = rows_for(&conn, "x@example.com")[0].0.clone();
    let y_id = rows_for(&conn, "y@example.com")[0].0.clone();
    drop(conn);

    h.triage("x@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true))
        .await;
    h.triage("y@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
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
    assert!(rows_for(&conn, "z@example.com").is_empty(), "unmatched detached row purged");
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
    let mut h = Harness::boot("replay-unresolved", state, fast_timing(Duration::from_millis(30)), true).await;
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

    h.triage("p@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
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
    assert_eq!(p[0].0, p_id, "detached row rebound by rfc_message_id on Archive fetch");
    assert_eq!(p[0].1.as_deref(), Some("Archive"));
    assert!(p[0].3.is_some());

    let q_rows: Vec<String> = conn
        .prepare("SELECT message_id FROM messages WHERE subject = 'NoMessageId'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(q_rows.len(), 1, "exactly one row for the moved message without Message-ID");
    assert_ne!(q_rows[0], q_id, "unresolvable row deleted, fresh row ingested from Archive");
    h.finish().await;
}

#[tokio::test]
async fn missing_destination_mapping_cancels_op_and_reverts_local_folder() {
    let mut state = mock_state(vec![mock_msg(10, Some("s@example.com"), "S", false)], false);
    state.supports_move = true;
    let mut h = Harness::boot("replay-missing-mapping", state, fast_timing(Duration::from_millis(30)), true).await;
    h.triage("s@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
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
async fn ops_persisted_before_restart_replay_first_on_boot() {
    let mut state = mock_state(vec![mock_msg(10, Some("boot@example.com"), "Boot", false)], true);
    state.supports_move = true;
    let mut h = Harness::boot("replay-restart", state, fast_timing(Duration::from_secs(30)), false).await;

    // Go offline, queue an op, and shut down with it still pending.
    h.imap.state.lock().unwrap().fail_next_opens = 100;
    h.triage("boot@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
        .await;
    h.wait(|s| s.connectivity == SyncConnectivity::Offline && s.pending_ops_count == 1)
        .await;
    let Harness {
        root,
        paths,
        creds,
        imap,
        core,
        acct_id,
        ..
    } = h;
    core.shutdown().await.expect("shutdown before restart");
    {
        let mut g = imap.state.lock().unwrap();
        g.fail_next_opens = 0;
        g.ops_log.clear();
    }

    let core = boot_core(&paths, &creds, &imap, fast_timing(Duration::from_secs(30))).await;
    let mut refresh_rx = core.subscribe_refresh();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let pending: i64 = SyncConnection::open(paths.db_path())
                .unwrap()
                .query_row("SELECT COUNT(*) FROM pending_ops", [], |r| r.get(0))
                .unwrap();
            let fetched = log_index(&imap.state.lock().unwrap().ops_log, "EXAMINE INBOX").is_some();
            if pending == 0 && fetched {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("boot cycle drains the persisted queue");

    let log = imap.state.lock().unwrap().ops_log.clone();
    let mv = log_index(&log, "UID MOVE 10 Archive").expect("replayed MOVE");
    let fetch = log_index(&log, "EXAMINE INBOX").expect("fetch phase");
    assert!(mv < fetch, "replay precedes fetch on the first cycle: {log:?}");

    core.manual_sync(Some(acct_id.clone())).await.expect("manual sync");
    wait_status(&mut refresh_rx, &acct_id, |s| {
        s.connectivity == SyncConnectivity::Online && s.pending_ops_count == 0
    })
    .await;
    let rows = rows_for(&SyncConnection::open(paths.db_path()).unwrap(), "boot@example.com");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.as_deref(), Some("Archive"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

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
async fn replay_expunge_from_trash_handles_uidplus_no_uidplus_rejection_and_missing_uid() {
    let mut state = mock_state(vec![], false);
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Trash"),
        mock_folder(
            40,
            Some(SpecialUse::Trash),
            vec![
                mock_msg(10, Some("e1@example.com"), "E1", false),
                mock_msg(11, Some("e2@example.com"), "E2", false),
                mock_msg(12, Some("e3@example.com"), "E3", false),
                mock_msg(13, Some("e4@example.com"), "E4", false),
            ],
        ),
    );
    let mut h = Harness::boot("replay-expunge", state, fast_timing(Duration::from_millis(30)), true).await;

    // 1. UIDPLUS enabled: STORE \Deleted + UID EXPUNGE removes remote UID 10.
    h.triage("e1@example.com", StandardFolder::Trash, ThreadTriageAction::ExpungeFromTrash).await;
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID STORE 10 +FLAGS.SILENT (\\Deleted)").is_some());
    assert!(log_index(&log, "UID EXPUNGE 10").is_some());
    assert!(h.imap.state.lock().unwrap().folders["Trash"].messages.iter().all(|m| m.uid != 10));

    // 2. UIDPLUS disabled: STORE \Deleted only, never UID EXPUNGE.
    h.imap.state.lock().unwrap().supports_uidplus = false;
    h.triage("e2@example.com", StandardFolder::Trash, ThreadTriageAction::ExpungeFromTrash).await;
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID STORE 11 +FLAGS.SILENT (\\Deleted)").is_some());
    assert!(log_index(&log, "UID EXPUNGE 11").is_none());

    // 3. UIDPLUS advertised but server rejects UID EXPUNGE: completes without stalling queue.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.supports_uidplus = true;
        g.reject_next_expunges = 1;
    }
    h.triage("e3@example.com", StandardFolder::Trash, ThreadTriageAction::ExpungeFromTrash).await;
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0, "rejected UID EXPUNGE must not stall queue");
    assert_eq!(status.connectivity, SyncConnectivity::ManualPaused);

    // 4. UID already expunged remotely: completes cleanly with no STORE/EXPUNGE.
    h.triage("e4@example.com", StandardFolder::Trash, ThreadTriageAction::ExpungeFromTrash).await;
    h.imap.state.lock().unwrap().folders.get_mut("Trash").unwrap().messages.retain(|m| m.uid != 13);
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID STORE 13").is_none());
    assert!(log_index(&log, "UID EXPUNGE 13").is_none());
    h.finish().await;
}

#[tokio::test]
async fn replay_move_to_trash_and_mark_not_junk_route_to_mapped_destinations() {
    let mut state = mock_state(vec![mock_msg(10, Some("tr@example.com"), "TrashMe", false)], false);
    state.supports_move = true;
    state.folders.insert(String::from("Trash"), mock_folder(50, Some(SpecialUse::Trash), vec![]));
    state.folders.insert(
        String::from("Junk"),
        mock_folder(60, Some(SpecialUse::Junk), vec![mock_msg(20, Some("jk@example.com"), "NotJunk", false)]),
    );
    let mut h = Harness::boot("replay-trash-junk", state, fast_timing(Duration::from_millis(30)), true).await;

    h.triage("tr@example.com", StandardFolder::Inbox, ThreadTriageAction::MoveToTrash).await;
    h.triage("jk@example.com", StandardFolder::Junk, ThreadTriageAction::MarkNotJunk).await;
    h.clear_ops_log();

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID MOVE 10 Trash").is_some(), "MoveToTrash targets Trash: {log:?}");
    assert!(log_index(&log, "UID MOVE 20 INBOX").is_some(), "MarkNotJunk targets INBOX: {log:?}");
    let conn = h.db();
    assert_eq!(rows_for(&conn, "tr@example.com")[0].1.as_deref(), Some("Trash"));
    assert_eq!(rows_for(&conn, "jk@example.com")[0].1.as_deref(), Some("INBOX"));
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
    let mut h = Harness::boot("replay-reject", state, fast_timing(Duration::from_millis(30)), true).await;

    // 1. Server rejects UID MOVE on first op: op cancels (folder reverts to inbox), second op still drains.
    h.triage("rej@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly).await;
    h.triage("ok@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true)).await;
    h.imap.state.lock().unwrap().reject_next_moves = 1;
    h.clear_ops_log();

    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert_eq!(status.connectivity, SyncConnectivity::ManualPaused);
    assert!(saw_update);
    let conn = h.db();
    assert_eq!(rows_for(&conn, "rej@example.com")[0].4, "inbox", "rejected move reverted local folder");
    assert!(!h.imap.state.lock().unwrap().folders["INBOX"].messages.iter().find(|m| m.uid == 11).unwrap().is_unread);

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
    let mut h = Harness::boot("replay-blobs", state, fast_timing(Duration::from_millis(30)), true).await;

    let conn = h.db();
    let rebind_id = rows_for(&conn, "blob-rebind@example.com")[0].0.clone();
    let prune_id = rows_for(&conn, "blob-prune@example.com")[0].0.clone();
    let acct_blobs_dir = h.paths.blobs_dir().join(h.acct_id.as_str());
    assert!(acct_blobs_dir.join(&rebind_id).is_dir(), "initial rebind blob dir exists");
    assert!(acct_blobs_dir.join(&prune_id).is_dir(), "initial prune blob dir exists");

    // Rotate UIDVALIDITY for rebind_id (new UID 77) while removing prune_id remotely, and queue a prune op.
    h.triage("blob-prune@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true)).await;
    {
        let mut g = h.imap.state.lock().unwrap();
        let inbox = g.folders.get_mut("INBOX").unwrap();
        inbox.uidvalidity = 99;
        inbox.messages = vec![mock_inline_msg(77, "blob-rebind@example.com", "RebindBlob")];
    }

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(acct_blobs_dir.join(&rebind_id).is_dir(), "rebound message keeps original blob dir");
    assert!(!acct_blobs_dir.join(&prune_id).exists(), "unrebound/pruned message blob dir removed");
    let remaining_dirs: Vec<_> = std::fs::read_dir(&acct_blobs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(remaining_dirs, vec![rebind_id], "orphan parsed blob dir was purged after rebind");
    h.finish().await;
}

#[tokio::test]
async fn missing_credentials_wake_reemits_offline_count_without_credential_retry() {
    let state = mock_state(vec![mock_msg(10, Some("mc@example.com"), "MC", true)], false);
    let mut h = Harness::boot("replay-missing-creds", state, fast_timing(Duration::from_secs(30)), false).await;

    // Delete IMAP credential and trigger a manual sync so worker pauses on MissingCredentials.
    h.creds
        .delete(&h.acct_id, crate::credentials::CredentialSlot::ImapPass)
        .expect("delete cred");
    h.core.manual_sync(Some(h.acct_id.clone())).await.expect("manual sync");
    let paused = h
        .wait(|s| s.connectivity == SyncConnectivity::Offline && s.missing_credentials && s.pending_ops_count == 0)
        .await;
    assert!(paused.missing_credentials);
    let opens_before = h.imap.state.lock().unwrap().session_opens;

    // Triage while credentials-paused -> WakePendingOps must re-emit Offline + missing_credentials + count 1.
    h.triage("mc@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true)).await;
    let updated = h
        .wait(|s| s.connectivity == SyncConnectivity::Offline && s.missing_credentials && s.pending_ops_count == 1)
        .await;
    assert_eq!(updated.pending_ops_count, 1);
    assert!(updated.missing_credentials);
    assert_eq!(h.imap.state.lock().unwrap().session_opens, opens_before);
    h.finish().await;
}

#[tokio::test]
async fn replay_offline_move_to_trash_then_expunge_expunges_destination_uid() {
    let mut state = mock_state(vec![mock_msg(10, Some("mte@example.com"), "TrashThenExpunge", false)], false);
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(String::from("Trash"), mock_folder(50, Some(SpecialUse::Trash), vec![]));
    let mut h = Harness::boot("replay-move-expunge", state, fast_timing(Duration::from_millis(30)), true).await;

    // Offline MoveToTrash followed by ExpungeFromTrash deletes the local row and sets message_id NULL on both ops.
    h.triage("mte@example.com", StandardFolder::Inbox, ThreadTriageAction::MoveToTrash).await;
    h.triage("mte@example.com", StandardFolder::Trash, ThreadTriageAction::ExpungeFromTrash).await;
    h.wait(|s| s.pending_ops_count == 2).await;
    h.clear_ops_log();

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID MOVE 10 Trash").is_some(), "move ran: {log:?}");
    assert!(log_index(&log, "UID EXPUNGE 1").is_some(), "chained expunge targeted Trash UID 1: {log:?}");
    assert!(
        h.imap.state.lock().unwrap().folders["Trash"].messages.is_empty(),
        "Trash copy was expunged remotely"
    );
    assert!(
        rows_for(&h.db(), "mte@example.com").is_empty(),
        "subsequent Trash fetch did not resurrect expunged message"
    );
    h.finish().await;
}

#[tokio::test]
async fn replay_rejected_flag_store_reverts_local_read_and_starred_flags() {
    let state = mock_state(vec![mock_msg(10, Some("rf@example.com"), "RejFlag", true)], false);
    let mut h = Harness::boot("replay-rej-flag", state, fast_timing(Duration::from_millis(30)), true).await;

    h.triage("rf@example.com", StandardFolder::Inbox, ThreadTriageAction::SetRead(true)).await;
    h.triage("rf@example.com", StandardFolder::Inbox, ThreadTriageAction::SetStarred(true)).await;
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
    let mut state = mock_state(vec![mock_msg(10, Some("def@example.com"), "DefChain", true)], true);
    state.supports_move = true;
    state.hide_header_search = true;
    let mut h = Harness::boot("replay-defer-chain", state, fast_timing(Duration::from_millis(30)), true).await;

    h.triage("def@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
        .await;
    h.triage("def@example.com", StandardFolder::Archive, ThreadTriageAction::SetRead(true))
        .await;
    h.clear_ops_log();

    // Sync 1: MOVE succeeds with unresolved dest UID -> SetRead is deferred (not cancelled), then Archive fetch rebinds its source_uid.
    let (status1, _) = h.sync_once().await;
    assert_eq!(status1.pending_ops_count, 1, "chained SetRead deferred and preserved across fetch");
    let pending_uid: Option<u32> = h
        .db()
        .query_row("SELECT source_uid FROM pending_ops LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pending_uid, Some(1), "Archive fetch rebound pending SetRead source_uid");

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
    let mut state = mock_state(vec![mock_msg(10, Some("dup@example.com"), "Dup", false)], true);
    state.supports_move = true;
    state.folders.get_mut("Archive").unwrap().messages.push(mock_msg(5, Some("dup@example.com"), "Dup", false));
    let mut h = Harness::boot("replay-dup-msgid", state, fast_timing(Duration::from_millis(30)), true).await;
    assert_eq!(rows_for(&h.db(), "dup@example.com").len(), 2);

    h.triage("dup@example.com", StandardFolder::Inbox, ThreadTriageAction::ArchiveThreadInboxOnly)
        .await;
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);

    let conn = h.db();
    let rows = rows_for(&conn, "dup@example.com");
    let mut uids: Vec<Option<u32>> = rows.iter().map(|r| r.3).collect();
    uids.sort();
    assert_eq!(uids, vec![Some(5), Some(6)], "existing Archive UID 5 preserved and moved row bound to new UID 6");
    h.finish().await;
}
