use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use super::replay::{mock_folder, mock_msg, wait_status};
use super::*;
use crate::ports::{NewMailToast, Notifier};
use crate::sync::notify::NotificationSettings;

#[derive(Default)]
struct RecordingNotifier {
    toasts: StdMutex<Vec<NewMailToast>>,
}

impl Notifier for RecordingNotifier {
    fn notify(&self, toast: &NewMailToast) {
        self.toasts.lock().expect("lock").push(toast.clone());
    }
}

impl RecordingNotifier {
    fn take(&self) -> Vec<NewMailToast> {
        std::mem::take(&mut *self.toasts.lock().expect("lock"))
    }
}

struct Fixture {
    root: PathBuf,
    paths: AppPaths,
    core: CoreHandle,
    imap: Arc<MockImapBackend>,
    recorder: Arc<RecordingNotifier>,
    acct_id: AccountId,
    refresh_rx: tokio::sync::broadcast::Receiver<RefreshSignal>,
}

impl Fixture {
    async fn boot(tag: &str, folders: HashMap<String, MockFolder>) -> Self {
        let (root, paths) = temp_paths(tag);
        let creds = Arc::new(InMemoryCredentialStore::default());
        let imap = Arc::new(MockImapBackend::new(MockImapState {
            folders,
            supports_idle: true,
            ..Default::default()
        }));
        let core = CoreHandle::boot_with_ports_hook_and_timing(
            paths.clone(),
            creds,
            Arc::clone(&imap) as Arc<dyn ImapBackend>,
            Arc::new(OkSmtpBackend),
            Arc::new(NoopAccountRemovalHook),
            SyncTimingConfig {
                initial_backoff: Duration::from_millis(15),
                max_backoff: Duration::from_millis(40),
                max_idle_cycle: Duration::from_secs(60),
                poll_override: Some(Duration::from_secs(60)),
            },
        )
        .await
        .expect("boot core");
        let recorder = Arc::new(RecordingNotifier::default());
        core.install_notifier(recorder.clone());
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
        core.update_account_preferences(
            &acct_id,
            AccountPreferenceUpdate::SetSyncInterval {
                sync_interval: SyncInterval::Manual,
            },
        )
        .await
        .expect("pause account");
        wait_status(&mut refresh_rx, &acct_id, |s| {
            s.connectivity == SyncConnectivity::ManualPaused
        })
        .await;
        Self {
            root,
            paths,
            core,
            imap,
            recorder,
            acct_id,
            refresh_rx,
        }
    }

    fn push_message(&self, folder: &str, uid: u32, rfc: Option<&str>, subject: &str) {
        let mut state = self.imap.state.lock().expect("lock");
        let folder = state
            .folders
            .get_mut(folder)
            .unwrap_or_else(|| panic!("missing {folder}"));
        folder.messages.push(mock_msg(uid, rfc, subject, true));
    }

    fn push_named_message(
        &self,
        folder: &str,
        uid: u32,
        rfc: &str,
        subject: &str,
        sender_name: &str,
    ) {
        let header = format!(
            "From: {sender_name} <a@example.com>\r\nSubject: {subject}\r\nMessage-ID: <{rfc}>\r\n\r\n"
        );
        let full = format!("{header}Body\r\n");
        let mut state = self.imap.state.lock().expect("lock");
        state
            .folders
            .get_mut(folder)
            .unwrap_or_else(|| panic!("missing {folder}"))
            .messages
            .push(MockMessage {
                uid,
                internal_date_ms: Timestamp::now().as_millisecond() - 10_000,
                size_bytes: full.len() as u64,
                is_unread: true,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: header.into_bytes(),
                rfc822_bytes: full.into_bytes(),
            });
    }

    fn bump_uidvalidity(&self, folder: &str, uidvalidity: u32) {
        let mut state = self.imap.state.lock().expect("lock");
        state.folders.get_mut(folder).expect("folder").uidvalidity = uidvalidity;
    }

    async fn sync(&mut self) -> SyncConnectivity {
        self.core
            .manual_sync(Some(self.acct_id.clone()))
            .await
            .expect("manual sync");
        let acct = self.acct_id.clone();
        let mut saw_syncing = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(RefreshSignal::SyncStatusChanged(status)) = self.refresh_rx.recv().await
                    && status.account_id == acct
                {
                    if status.connectivity == SyncConnectivity::Syncing {
                        saw_syncing = true;
                    } else if saw_syncing {
                        return status.connectivity;
                    }
                }
            }
        })
        .await
        .expect("sync cycle")
    }

    fn thread_for(&self, rfc: &str) -> ThreadId {
        let conn = SyncConnection::open(self.paths.db_path()).expect("db");
        let raw: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = ?1",
                rusqlite::params![rfc],
                |row| row.get(0),
            )
            .expect("thread");
        ThreadId::parse(&raw).expect("thread id")
    }

    async fn finish(self) {
        self.core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn folders_with_inbox_and_junk() -> HashMap<String, MockFolder> {
    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        mock_folder(
            100,
            None,
            vec![mock_msg(1, Some("initial@example.com"), "Initial", true)],
        ),
    );
    folders.insert(
        String::from("Junk"),
        mock_folder(200, Some(SpecialUse::Junk), Vec::new()),
    );
    folders.insert(
        String::from("Archive"),
        mock_folder(300, Some(SpecialUse::Archive), Vec::new()),
    );
    folders
}

#[tokio::test]
async fn toasts_fire_only_for_new_unseen_inbox_mail_and_respect_mutes() {
    let mut fixture = Fixture::boot("notify-eligibility", folders_with_inbox_and_junk()).await;
    assert!(
        fixture.recorder.take().is_empty(),
        "the initial sync burst must stay silent"
    );

    // A Junk message and two new Inbox messages arrive together: exactly two toasts.
    fixture.push_message("Junk", 1, Some("junk-new@example.com"), "Junk new");
    fixture.push_named_message("INBOX", 2, "inbox-new@example.com", "Inbox new", "Alice");
    fixture.push_named_message(
        "INBOX",
        3,
        "inbox-second@example.com",
        "Inbox second",
        "Bob",
    );
    fixture.sync().await;
    let toasts = fixture.recorder.take();
    assert_eq!(toasts.len(), 2, "one toast per eligible Inbox message");
    let first = toasts
        .iter()
        .find(|toast| toast.subject == "Inbox new")
        .expect("first Inbox toast");
    assert_eq!(first.thread_id, fixture.thread_for("inbox-new@example.com"));
    assert_eq!(first.sender_display_name, "Alice");
    let second = toasts
        .iter()
        .find(|toast| toast.subject == "Inbox second")
        .expect("second Inbox toast");
    assert_eq!(
        second.thread_id,
        fixture.thread_for("inbox-second@example.com")
    );
    assert_eq!(second.sender_display_name, "Bob");

    // Already-seen rfc id (MarkNotJunk move / duplicate) and missing rfc id stay silent.
    fixture.push_message("INBOX", 4, Some("inbox-new@example.com"), "Duplicate");
    fixture.push_message("INBOX", 5, None, "No message id");
    fixture.sync().await;
    assert!(fixture.recorder.take().is_empty());

    // Per-account mute suppresses the next cycle without a restart.
    let muted = fixture
        .core
        .update_account_preferences(
            &fixture.acct_id,
            AccountPreferenceUpdate::SetNotificationsEnabled { enabled: false },
        )
        .await
        .expect("mute account");
    assert!(!muted.notifications_enabled);
    fixture.push_message("INBOX", 6, Some("muted@example.com"), "Muted");
    fixture.sync().await;
    assert!(fixture.recorder.take().is_empty());

    // Re-enabling notifies again, proving the cycle reads SQLite each time.
    fixture
        .core
        .update_account_preferences(
            &fixture.acct_id,
            AccountPreferenceUpdate::SetNotificationsEnabled { enabled: true },
        )
        .await
        .expect("unmute account");
    fixture.push_message("INBOX", 7, Some("unmuted@example.com"), "Unmuted");
    fixture.sync().await;
    let toasts = fixture.recorder.take();
    assert_eq!(toasts.len(), 1);
    assert_eq!(toasts[0].subject, "Unmuted");

    fixture.finish().await;
}

#[tokio::test]
async fn global_mute_and_uidvalidity_reset_stay_silent() {
    let mut fixture = Fixture::boot("notify-global-resync", folders_with_inbox_and_junk()).await;
    assert!(fixture.recorder.take().is_empty());

    let settings = fixture
        .core
        .set_global_notifications_enabled(false)
        .await
        .expect("global mute");
    assert!(!settings.global_notifications_enabled);
    fixture.push_message("INBOX", 2, Some("global-muted@example.com"), "Global muted");
    fixture.sync().await;
    assert!(fixture.recorder.take().is_empty());

    let settings = fixture
        .core
        .set_global_notifications_enabled(true)
        .await
        .expect("global unmute");
    assert!(settings.global_notifications_enabled);
    fixture.push_message(
        "INBOX",
        3,
        Some("global-unmuted@example.com"),
        "Global unmuted",
    );
    fixture.sync().await;
    let toasts = fixture.recorder.take();
    assert_eq!(toasts.len(), 1);
    assert_eq!(toasts[0].subject, "Global unmuted");

    fixture.bump_uidvalidity("INBOX", 101);
    fixture.push_message("INBOX", 4, Some("resync@example.com"), "During resync");
    fixture.sync().await;
    assert!(
        fixture.recorder.take().is_empty(),
        "a UIDVALIDITY reset fetch never notifies"
    );

    fixture.finish().await;
}

#[tokio::test]
async fn notification_state_read_failure_suppresses_toasts_without_aborting_sync() {
    let mut fixture =
        Fixture::boot("notify-state-read-failure", folders_with_inbox_and_junk()).await;
    assert!(fixture.recorder.take().is_empty());

    {
        let conn = SyncConnection::open(fixture.paths.db_path()).expect("db");
        conn.execute("DROP TABLE app_settings", []).expect("drop");
    }

    fixture.push_named_message(
        "INBOX",
        2,
        "still-ingested@example.com",
        "Still ingested",
        "Alice",
    );
    let status = fixture.sync().await;
    assert!(
        fixture.recorder.take().is_empty(),
        "a failed notification read must fail closed"
    );
    let conn = SyncConnection::open(fixture.paths.db_path()).expect("db");
    let ingested: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE rfc_message_id = ?1",
            rusqlite::params!["still-ingested@example.com"],
            |row| row.get(0),
        )
        .expect("count messages");
    drop(conn);
    assert_eq!(ingested, 1, "ingestion must still commit");
    assert_eq!(
        status,
        SyncConnectivity::ManualPaused,
        "the cycle must not end in an error"
    );

    fixture.finish().await;
}

#[tokio::test]
async fn notification_state_defaults_to_suppressed_for_unknown_accounts() {
    let (root, paths) = temp_paths("notify-state-default");
    let store = crate::store::SqliteStore::open(paths).await.expect("store");
    let state = store
        .notification_state(&AccountId::new_v7())
        .await
        .expect("state");
    assert_eq!(state, NotificationSettings::SUPPRESSED);
    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn seen_rfc_message_ids_errors_when_messages_table_is_unavailable() {
    let (root, paths) = temp_paths("notify-seen-read-failure");
    let db_path = paths.db_path();
    let store = crate::store::SqliteStore::open(paths).await.expect("store");
    {
        let conn = SyncConnection::open(&db_path).expect("db");
        conn.execute("ALTER TABLE messages RENAME TO messages_gone", [])
            .expect("rename messages");
    }
    assert!(
        store
            .seen_rfc_message_ids(&AccountId::new_v7(), &[String::from("<x@example.com>")])
            .await
            .is_err()
    );
    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn same_batch_mixed_case_rfc_message_ids_emit_only_one_toast() {
    let mut fixture = Fixture::boot("notify-mixed-case-batch", folders_with_inbox_and_junk()).await;
    assert!(fixture.recorder.take().is_empty());

    fixture.push_named_message(
        "INBOX",
        10,
        "DupToast@Gmail.COM",
        "Mixed Case Batch",
        "Alice",
    );
    fixture.push_named_message(
        "INBOX",
        11,
        "duptoast@gmail.com",
        "Mixed Case Batch",
        "Alice",
    );
    fixture.sync().await;

    let toasts = fixture.recorder.take();
    assert_eq!(
        toasts.len(),
        1,
        "same-batch mixed-case rfc_message_id duplicates must emit only one toast: {toasts:?}"
    );

    fixture.finish().await;
}

#[tokio::test]
async fn first_sync_guard2_defers_initial_sync_completed_and_avoids_toast_burst() {
    let (root, paths) = temp_paths("first-sync-guard2");
    let creds = Arc::new(InMemoryCredentialStore::default());

    let mut folders = HashMap::new();
    let inbox_msgs: Vec<MockMessage> = (1..=5)
        .map(|uid| {
            mock_msg(
                uid,
                Some(&format!("init-{uid}@example.com")),
                &format!("Init {uid}"),
                true,
            )
        })
        .collect();
    folders.insert(String::from("INBOX"), mock_folder(100, None, inbox_msgs));
    folders.insert(
        String::from("Archive"),
        mock_folder(300, Some(SpecialUse::Archive), Vec::new()),
    );

    let mut empty_search_all_folders = std::collections::HashSet::new();
    empty_search_all_folders.insert(String::from("INBOX"));
    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: false,
        empty_search_all_folders,
        ..Default::default()
    }));

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        creds,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(40),
            max_idle_cycle: Duration::from_secs(60),
            poll_override: Some(Duration::from_secs(60)),
        },
    )
    .await
    .expect("boot core");
    let recorder = Arc::new(RecordingNotifier::default());
    core.install_notifier(recorder.clone());
    let mut control_rx = core
        .take_control_receiver()
        .await
        .expect("take control receiver");
    let mut refresh_rx = core.subscribe_refresh();

    let acct_id = core
        .add_account(sample_add_request())
        .await
        .expect("add account")
        .account_id;

    // First sync hits Guard 2 (`all_uids = []`, `exists = 5`): Online, but initial sync NOT done.
    let first_status = wait_status(&mut refresh_rx, &acct_id, |s| {
        s.connectivity == SyncConnectivity::Online
    })
    .await;
    assert!(
        !first_status.initial_sync_completed,
        "Guard 2 on first-sync INBOX must not mark initial_sync_completed"
    );
    assert!(recorder.take().is_empty());
    let mut initial_events = 0usize;
    while let Ok(ev) = control_rx.try_recv() {
        if matches!(ev, CoreEvent::InitialSyncCompleted(ref id) if id == &acct_id) {
            initial_events += 1;
        }
    }
    assert_eq!(
        initial_events, 0,
        "InitialSyncCompleted must not fire while first-sync INBOX hits Guard 2"
    );

    {
        let conn = SyncConnection::open(paths.db_path()).expect("db");
        let cursor: (Option<u32>, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings \
                 WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("inbox cursor");
        assert_eq!(
            cursor,
            (None, None),
            "Guard 2 must skip Step 4d cursor write on first-sync INBOX"
        );
        let init_flag: i64 = conn
            .query_row(
                "SELECT initial_sync_completed FROM accounts WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
                |r| r.get(0),
            )
            .expect("init flag");
        assert_eq!(init_flag, 0);
    }

    // Clear Guard 2 and run the healthy sync: completes initial sync once with zero toasts.
    imap.state.lock().unwrap().empty_search_all_folders.clear();
    core.manual_sync(Some(acct_id.clone()))
        .await
        .expect("healthy manual sync");
    let healthy_status = wait_status(&mut refresh_rx, &acct_id, |s| {
        s.connectivity == SyncConnectivity::Online && s.initial_sync_completed
    })
    .await;
    assert!(healthy_status.initial_sync_completed);
    assert!(
        recorder.take().is_empty(),
        "healthy first sync after Guard 2 must not burst initial-mail toasts"
    );
    while let Ok(ev) = control_rx.try_recv() {
        if matches!(ev, CoreEvent::InitialSyncCompleted(ref id) if id == &acct_id) {
            initial_events += 1;
        }
    }
    assert_eq!(
        initial_events, 1,
        "InitialSyncCompleted must fire exactly once on the healthy recovery cycle"
    );

    {
        let conn = SyncConnection::open(paths.db_path()).expect("db");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .expect("msg count");
        assert_eq!(count, 5, "all 5 initial INBOX messages ingested");
    }

    // Subsequent incremental Guard 2 preserves `initial_sync_completed = true` and existing rows.
    imap.state
        .lock()
        .unwrap()
        .empty_search_all_folders
        .insert(String::from("INBOX"));
    core.manual_sync(Some(acct_id.clone()))
        .await
        .expect("incremental guard2 sync");
    let mut saw_syncing = false;
    let inc_status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(status)) = refresh_rx.recv().await
                && status.account_id == acct_id
            {
                if status.connectivity == SyncConnectivity::Syncing {
                    saw_syncing = true;
                } else if saw_syncing {
                    return status;
                }
            }
        }
    })
    .await
    .expect("incremental cycle");
    assert!(
        inc_status.initial_sync_completed,
        "incremental Guard 2 must preserve initial_sync_completed = true"
    );
    {
        let conn = SyncConnection::open(paths.db_path()).expect("db");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .expect("msg count after incremental guard2");
        assert_eq!(count, 5, "incremental Guard 2 must preserve existing rows");
        let cursor: (Option<u32>, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings \
                 WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("inbox cursor after incremental guard2");
        assert_eq!(
            cursor,
            (Some(100), Some(5)),
            "incremental Guard 2 must preserve existing INBOX cursor"
        );
    }

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);

    // Empty INBOX (`exists == 0`) still completes initial sync on the first cycle.
    let (empty_root, empty_paths) = temp_paths("first-sync-empty-inbox");
    let mut empty_folders = HashMap::new();
    empty_folders.insert(String::from("INBOX"), mock_folder(100, None, Vec::new()));
    let empty_imap = Arc::new(MockImapBackend::new(MockImapState {
        folders: empty_folders,
        supports_idle: false,
        ..Default::default()
    }));
    let empty_core = CoreHandle::boot_with_ports_hook_and_timing(
        empty_paths.clone(),
        Arc::new(InMemoryCredentialStore::default()),
        empty_imap as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(40),
            max_idle_cycle: Duration::from_secs(60),
            poll_override: Some(Duration::from_secs(60)),
        },
    )
    .await
    .expect("boot empty core");
    let mut empty_ctrl = empty_core
        .take_control_receiver()
        .await
        .expect("take control");
    let mut empty_refresh = empty_core.subscribe_refresh();
    let empty_acct = empty_core
        .add_account(sample_add_request())
        .await
        .expect("add empty account")
        .account_id;
    let empty_status = wait_status(&mut empty_refresh, &empty_acct, |s| {
        s.connectivity == SyncConnectivity::Online && s.initial_sync_completed
    })
    .await;
    assert!(empty_status.initial_sync_completed);
    let mut empty_init_events = 0usize;
    while let Ok(ev) = empty_ctrl.try_recv() {
        if matches!(ev, CoreEvent::InitialSyncCompleted(ref id) if id == &empty_acct) {
            empty_init_events += 1;
        }
    }
    assert_eq!(
        empty_init_events, 1,
        "truly empty INBOX (exists == 0) must complete initial sync"
    );

    empty_core.shutdown().await.expect("shutdown empty");
    let _ = std::fs::remove_dir_all(&empty_root);
}
