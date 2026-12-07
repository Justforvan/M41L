//! Story 2.4 end-to-end replay tests through `CoreHandle::triage_thread` + `SyncSupervisor`
//! against the mock IMAP backend: FIFO drain, chained ops, MOVE/COPY fallbacks, expunged UIDs,
//! crash-safe moves, UIDVALIDITY rotation, unresolved destinations, and pending counts.

use super::*;
use crate::domain::{ThreadId, ThreadTriageAction};
use crate::net::imap_quoted_message_id;

pub(super) const INBOX_UV: u32 = 100;
const ARCHIVE_UV: u32 = 200;

pub(super) fn mock_msg(uid: u32, rfc: Option<&str>, subject: &str, unread: bool) -> MockMessage {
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

pub(super) fn mock_folder(
    uidvalidity: u32,
    special_use: Option<SpecialUse>,
    messages: Vec<MockMessage>,
) -> MockFolder {
    MockFolder {
        uidvalidity,
        special_use,
        messages,
    }
}

/// INBOX (`INBOX_UV`) with `inbox` messages plus an empty `Archive` (`ARCHIVE_UV`) when `with_archive`.
pub(super) fn mock_state(inbox: Vec<MockMessage>, with_archive: bool) -> MockImapState {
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

pub(super) fn fast_timing(initial_backoff: Duration) -> SyncTimingConfig {
    SyncTimingConfig {
        initial_backoff,
        max_backoff: initial_backoff * 2,
        max_idle_cycle: Duration::from_secs(60),
        poll_override: Some(Duration::from_secs(60)),
    }
}

pub(super) struct Harness {
    pub(super) root: PathBuf,
    pub(super) paths: AppPaths,
    pub(super) creds: Arc<InMemoryCredentialStore>,
    pub(super) imap: Arc<MockImapBackend>,
    pub(super) core: CoreHandle,
    pub(super) acct_id: AccountId,
    refresh_rx: tokio::sync::broadcast::Receiver<RefreshSignal>,
}

impl Harness {
    /// Boots a core, adds one account, waits for its initial sync, and (when `manual`) pauses it.
    pub(super) async fn boot(
        tag: &str,
        state: MockImapState,
        timing: SyncTimingConfig,
        manual: bool,
    ) -> Self {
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
            h.wait(|s| s.connectivity == SyncConnectivity::ManualPaused)
                .await;
        }
        h
    }

    pub(super) async fn set_interval(&self, sync_interval: SyncInterval) {
        self.core
            .update_account_preferences(
                &self.acct_id,
                AccountPreferenceUpdate::SetSyncInterval { sync_interval },
            )
            .await
            .expect("set sync interval");
    }

    pub(super) async fn wait(
        &mut self,
        pred: impl Fn(&crate::domain::SyncStatus) -> bool,
    ) -> crate::domain::SyncStatus {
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

    pub(super) async fn triage(
        &self,
        rfc: &str,
        folder: StandardFolder,
        action: ThreadTriageAction,
    ) {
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
    pub(super) async fn sync_once(&mut self) -> (crate::domain::SyncStatus, bool) {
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

    pub(super) fn ops_log(&self) -> Vec<String> {
        self.imap.state.lock().unwrap().ops_log.clone()
    }

    pub(super) fn clear_ops_log(&self) {
        self.imap.state.lock().unwrap().ops_log.clear();
    }

    pub(super) fn db(&self) -> SyncConnection {
        SyncConnection::open(self.paths.db_path()).expect("open db")
    }

    pub(super) async fn finish(self) {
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

pub(super) async fn wait_status(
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
pub(super) type MsgRow = (
    String,
    Option<String>,
    Option<u32>,
    Option<u32>,
    String,
    bool,
    bool,
);

pub(super) fn rows_for(conn: &SyncConnection, rfc: &str) -> Vec<MsgRow> {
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

pub(super) fn pending_count(conn: &SyncConnection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM pending_ops", [], |r| r.get(0))
        .unwrap()
}

pub(super) fn log_index(log: &[String], needle: &str) -> Option<usize> {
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
async fn replay_uid_move_rebinds_row_and_chained_flag_inherits_destination_uid() {
    let mut state = mock_state(
        vec![mock_msg(10, Some("m10@example.com"), "Move", true)],
        true,
    );
    state.supports_move = true;
    state.supports_uidplus = true;
    let mut h = Harness::boot(
        "replay-move-chain",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;
    let original_id = rows_for(&h.db(), "m10@example.com")[0].0.clone();

    h.triage(
        "m10@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
    .await;
    h.triage(
        "m10@example.com",
        StandardFolder::Archive,
        ThreadTriageAction::SetRead(true),
    )
    .await;
    h.wait(|s| s.pending_ops_count == 2).await;
    h.clear_ops_log();

    let (status, saw_update) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    assert!(saw_update, "replay must emit MailboxUpdated");

    let log = h.ops_log();
    let mv = log_index(&log, "UID MOVE 10 Archive").expect("UID MOVE issued");
    let store =
        log_index(&log, "UID STORE 1 +FLAGS.SILENT (\\Seen)").expect("chained STORE on new UID");
    assert!(mv < store, "ops replay in op_seq order: {log:?}");
    let first_fetch_examine = log_index(&log, "EXAMINE INBOX").expect("fetch phase");
    assert!(
        store < first_fetch_examine,
        "replay runs before the fetch loop: {log:?}"
    );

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
        assert!(
            !g.folders["Archive"].messages[0].is_unread,
            "\\Seen stored remotely"
        );
    }
    h.finish().await;
}

#[tokio::test]
async fn replay_copy_fallback_expunges_only_with_uidplus() {
    for uidplus in [true, false] {
        let mut state = mock_state(
            vec![mock_msg(10, Some("c10@example.com"), "Copy", false)],
            true,
        );
        state.supports_move = false;
        state.supports_uidplus = uidplus;
        let tag = if uidplus {
            "replay-copy-uidplus"
        } else {
            "replay-copy-plain"
        };
        let mut h = Harness::boot(tag, state, fast_timing(Duration::from_millis(30)), true).await;
        h.triage(
            "c10@example.com",
            StandardFolder::Inbox,
            ThreadTriageAction::ArchiveThreadInboxOnly,
        )
        .await;
        h.clear_ops_log();
        let (status, _) = h.sync_once().await;
        assert_eq!(status.pending_ops_count, 0);

        let log = h.ops_log();
        let copy = log_index(&log, "UID COPY 10 Archive").expect("UID COPY");
        let del =
            log_index(&log, "UID STORE 10 +FLAGS.SILENT (\\Deleted)").expect("STORE \\Deleted");
        assert!(copy < del);
        assert!(log_index(&log, "UID MOVE").is_none());
        assert_eq!(
            log_index(&log, "UID EXPUNGE 10").is_some(),
            uidplus,
            "{log:?}"
        );
        assert!(!log.iter().any(|l| l == "EXPUNGE"), "never a plain EXPUNGE");

        let rows = rows_for(&h.db(), "c10@example.com");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.as_deref(), Some("Archive"));
        assert_eq!(rows[0].3, Some(1));
        h.finish().await;
    }
}

#[tokio::test]
async fn ops_persisted_before_restart_replay_first_on_boot() {
    let mut state = mock_state(
        vec![mock_msg(10, Some("boot@example.com"), "Boot", false)],
        true,
    );
    state.supports_move = true;
    let mut h = Harness::boot(
        "replay-restart",
        state,
        fast_timing(Duration::from_secs(30)),
        false,
    )
    .await;

    // Go offline, queue an op, and shut down with it still pending.
    h.imap.state.lock().unwrap().fail_next_opens = 100;
    h.triage(
        "boot@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::ArchiveThreadInboxOnly,
    )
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
    assert!(
        mv < fetch,
        "replay precedes fetch on the first cycle: {log:?}"
    );

    core.manual_sync(Some(acct_id.clone()))
        .await
        .expect("manual sync");
    wait_status(&mut refresh_rx, &acct_id, |s| {
        s.connectivity == SyncConnectivity::Online && s.pending_ops_count == 0
    })
    .await;
    let rows = rows_for(
        &SyncConnection::open(paths.db_path()).unwrap(),
        "boot@example.com",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.as_deref(), Some("Archive"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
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
    let mut h = Harness::boot(
        "replay-expunge",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    // 1. UIDPLUS enabled: STORE \Deleted + UID EXPUNGE removes remote UID 10.
    h.triage(
        "e1@example.com",
        StandardFolder::Trash,
        ThreadTriageAction::ExpungeFromTrash,
    )
    .await;
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(log_index(&log, "UID STORE 10 +FLAGS.SILENT (\\Deleted)").is_some());
    assert!(log_index(&log, "UID EXPUNGE 10").is_some());
    assert!(
        h.imap.state.lock().unwrap().folders["Trash"]
            .messages
            .iter()
            .all(|m| m.uid != 10)
    );

    // 2. UIDPLUS disabled: STORE \Deleted only, never UID EXPUNGE.
    h.imap.state.lock().unwrap().supports_uidplus = false;
    h.triage(
        "e2@example.com",
        StandardFolder::Trash,
        ThreadTriageAction::ExpungeFromTrash,
    )
    .await;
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
    h.triage(
        "e3@example.com",
        StandardFolder::Trash,
        ThreadTriageAction::ExpungeFromTrash,
    )
    .await;
    h.clear_ops_log();
    let (status, _) = h.sync_once().await;
    assert_eq!(
        status.pending_ops_count, 0,
        "rejected UID EXPUNGE must not stall queue"
    );
    assert_eq!(status.connectivity, SyncConnectivity::ManualPaused);

    // 4. UID already expunged remotely: completes cleanly with no STORE/EXPUNGE.
    h.triage(
        "e4@example.com",
        StandardFolder::Trash,
        ThreadTriageAction::ExpungeFromTrash,
    )
    .await;
    h.imap
        .state
        .lock()
        .unwrap()
        .folders
        .get_mut("Trash")
        .unwrap()
        .messages
        .retain(|m| m.uid != 13);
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
    let mut state = mock_state(
        vec![mock_msg(10, Some("tr@example.com"), "TrashMe", false)],
        false,
    );
    state.supports_move = true;
    state.folders.insert(
        String::from("Trash"),
        mock_folder(50, Some(SpecialUse::Trash), vec![]),
    );
    state.folders.insert(
        String::from("Junk"),
        mock_folder(
            60,
            Some(SpecialUse::Junk),
            vec![mock_msg(20, Some("jk@example.com"), "NotJunk", false)],
        ),
    );
    let mut h = Harness::boot(
        "replay-trash-junk",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    h.triage(
        "tr@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::MoveToTrash,
    )
    .await;
    h.triage(
        "jk@example.com",
        StandardFolder::Junk,
        ThreadTriageAction::MarkNotJunk,
    )
    .await;
    h.clear_ops_log();

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(
        log_index(&log, "UID MOVE 10 Trash").is_some(),
        "MoveToTrash targets Trash: {log:?}"
    );
    assert!(
        log_index(&log, "UID MOVE 20 INBOX").is_some(),
        "MarkNotJunk targets INBOX: {log:?}"
    );
    let conn = h.db();
    assert_eq!(
        rows_for(&conn, "tr@example.com")[0].1.as_deref(),
        Some("Trash")
    );
    assert_eq!(
        rows_for(&conn, "jk@example.com")[0].1.as_deref(),
        Some("INBOX")
    );
    h.finish().await;
}

#[tokio::test]
async fn replay_offline_move_to_trash_then_expunge_expunges_destination_uid() {
    let mut state = mock_state(
        vec![mock_msg(
            10,
            Some("mte@example.com"),
            "TrashThenExpunge",
            false,
        )],
        false,
    );
    state.supports_move = true;
    state.supports_uidplus = true;
    state.folders.insert(
        String::from("Trash"),
        mock_folder(50, Some(SpecialUse::Trash), vec![]),
    );
    let mut h = Harness::boot(
        "replay-move-expunge",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    // Offline MoveToTrash followed by ExpungeFromTrash deletes the local row and sets message_id NULL on both ops.
    h.triage(
        "mte@example.com",
        StandardFolder::Inbox,
        ThreadTriageAction::MoveToTrash,
    )
    .await;
    h.triage(
        "mte@example.com",
        StandardFolder::Trash,
        ThreadTriageAction::ExpungeFromTrash,
    )
    .await;
    h.wait(|s| s.pending_ops_count == 2).await;
    h.clear_ops_log();

    let (status, _) = h.sync_once().await;
    assert_eq!(status.pending_ops_count, 0);
    let log = h.ops_log();
    assert!(
        log_index(&log, "UID MOVE 10 Trash").is_some(),
        "move ran: {log:?}"
    );
    assert!(
        log_index(&log, "UID EXPUNGE 1").is_some(),
        "chained expunge targeted Trash UID 1: {log:?}"
    );
    assert!(
        h.imap.state.lock().unwrap().folders["Trash"]
            .messages
            .is_empty(),
        "Trash copy was expunged remotely"
    );
    assert!(
        rows_for(&h.db(), "mte@example.com").is_empty(),
        "subsequent Trash fetch did not resurrect expunged message"
    );
    h.finish().await;
}
