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
