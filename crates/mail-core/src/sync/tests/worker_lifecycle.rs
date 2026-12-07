use super::*;

#[tokio::test]
async fn missing_credentials_pauses_worker_cleanly_without_spin_loop() {
    let (root, paths) = temp_paths("missing-creds");
    let creds = Arc::new(CountingMissingCredStore {
        get_calls: AtomicUsize::new(0),
    });
    let imap = Arc::new(MockImapBackend::new(MockImapState::default()));
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(20),
        max_idle_cycle: Duration::from_millis(50),
        poll_override: Some(Duration::from_millis(20)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        Arc::clone(&creds) as Arc<dyn CredentialStore>,
        imap,
        smtp,
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot");

    let mut refresh_rx = core.subscribe_refresh();
    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");

    let mut saw_missing = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !saw_missing && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(status))) =
            tokio::time::timeout(Duration::from_millis(300), refresh_rx.recv()).await
            && status.account_id == acct.account_id
            && status.missing_credentials
        {
            assert_eq!(status.connectivity, SyncConnectivity::Offline);
            saw_missing = true;
        }
    }
    assert!(
        saw_missing,
        "must emit SyncStatusChanged with missing_credentials=true"
    );

    // Wait 120ms (> 6x max_backoff) and verify zero spin-loop retries occurred.
    let calls_at_pause = creds.get_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        creds.get_calls.load(Ordering::SeqCst),
        calls_at_pause,
        "worker must not spin-loop while paused on MissingCredentials"
    );

    // Switching to Manual interval persists cleanly offline.
    let updated = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetSyncInterval {
                sync_interval: SyncInterval::Manual,
            },
        )
        .await
        .expect("set manual interval");
    assert_eq!(updated.sync_interval, SyncInterval::Manual);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn manual_boot_pauses_without_imap_and_idle_backoff_remove_and_cred_recovery_work() {
    use crate::domain::UpdateAccountConnectionRequest;

    // 1. Account configured with SyncInterval::Manual boots without opening IMAP, emits ManualPaused,
    //    and resumes cleanly on manual_sync.
    let (root1, paths1) = temp_paths("manual-boot");
    paths1.ensure_protected_dirs().expect("dirs");
    let acct_manual = AccountId::new_v7();
    let ident_manual = crate::domain::SenderIdentityId::new_v7();
    {
        let conn = SyncConnection::open(paths1.db_path()).expect("seed manual db");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch("PRAGMA user_version = 1;").expect("v1");
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (?1, 'Manual', 'custom', 'imap.example.com', 993, 'implicit_tls', 'u',
                      'smtp.example.com', 587, 'required_starttls', 'u', 0, 'sender_identity',
                      'manual', 1, '2026-01-01T00:00:00Z', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![acct_manual.as_str()],
        )
        .expect("insert manual account");
        conn.execute(
            "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
             VALUES (?1, ?2, 'Manual', 'm@example.com', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![ident_manual.as_str(), acct_manual.as_str()],
        )
        .expect("insert identity");
    }
    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 1,
            special_use: None,
            messages: Vec::new(),
        },
    );
    let imap_manual = Arc::new(MockImapBackend::new(MockImapState {
        folders: folders.clone(),
        supports_idle: true,
        ..Default::default()
    }));
    let creds1 = Arc::new(InMemoryCredentialStore::default());
    creds1
        .set(
            &acct_manual,
            CredentialSlot::ImapPass,
            &SecretString::new("pw"),
        )
        .unwrap();
    let core1 = CoreHandle::boot_with_ports_hook_and_timing(
        paths1.clone(),
        creds1,
        Arc::clone(&imap_manual) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(60),
            max_idle_cycle: Duration::from_millis(40),
            poll_override: Some(Duration::from_millis(50)),
        },
    )
    .await
    .expect("boot manual");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        imap_manual.state.lock().unwrap().session_opens,
        0,
        "Manual account must not open IMAP on startup"
    );
    core1
        .manual_sync(Some(acct_manual.clone()))
        .await
        .expect("manual sync");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while imap_manual.state.lock().unwrap().session_opens == 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(imap_manual.state.lock().unwrap().session_opens, 1);

    // Confirm remove stops live worker cleanly.
    core1
        .confirm_remove_account(&acct_manual)
        .await
        .expect("remove manual account");
    assert!(
        core1
            .sync_supervisor()
            .socket_permits_snapshot(&acct_manual)
            .await
            .is_none(),
        "worker must be stopped and removed"
    );
    core1.shutdown().await.expect("shutdown 1");
    let _ = std::fs::remove_dir_all(&root1);

    // 2. IDLE cycling + transient failure backoff + manual_sync reset + MissingCredentials recovery via update_account_connection.
    struct FlakyImap {
        fail_remaining: AtomicUsize,
        opens: AtomicUsize,
        inner: MockImapBackend,
    }
    impl ImapBackend for FlakyImap {
        fn supports_sync(&self) -> bool {
            true
        }
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
        fn open_sync_session<'a>(
            &'a self,
            params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<Box<dyn ImapSyncSession>, CoreError>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self
                .fail_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                .is_ok()
            {
                return Box::pin(async {
                    Err(CoreError::ConnectionFailed {
                        host: String::from("imap.example.com"),
                        port: 993,
                        reason: "transient_fail",
                    })
                });
            }
            self.inner.open_sync_session(params)
        }
    }

    let (root2, paths2) = temp_paths("flaky-and-recover");
    let flaky = Arc::new(FlakyImap {
        fail_remaining: AtomicUsize::new(1),
        opens: AtomicUsize::new(0),
        inner: MockImapBackend::new(MockImapState {
            folders,
            supports_idle: true,
            ..Default::default()
        }),
    });
    let creds2 = Arc::new(InMemoryCredentialStore::default());
    let core2 = CoreHandle::boot_with_ports_hook_and_timing(
        paths2.clone(),
        Arc::clone(&creds2) as Arc<dyn CredentialStore>,
        Arc::clone(&flaky) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(60),
            max_idle_cycle: Duration::from_millis(35),
            poll_override: None,
        },
    )
    .await
    .expect("boot core2");

    let mut refresh_rx = core2.subscribe_refresh();
    let acct2 = core2
        .add_account(sample_add_request())
        .await
        .expect("add acct2");

    // Wait for first transient failure -> Offline status.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_offline = false;
    while !saw_offline && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Offline
            && !s.missing_credentials
        {
            saw_offline = true;
        }
    }
    assert!(saw_offline, "transient error must enter Offline backoff");

    // manual_sync resets the 10s backoff immediately and succeeds -> enters IDLE cycling.
    core2
        .manual_sync(Some(acct2.account_id.clone()))
        .await
        .expect("manual reset");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_online = false;
    while !saw_online && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Online
        {
            saw_online = true;
        }
    }
    assert!(
        saw_online,
        "manual_sync must reset backoff and reach Online"
    );

    // Let IDLE cycle at least once (35ms max_idle_cycle).
    let opens_before_cycle = flaky.opens.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(
        flaky.opens.load(Ordering::SeqCst) > opens_before_cycle,
        "IDLE cycle elapsed must trigger re-sync"
    );

    // Delete ImapPass -> next sync pauses with missing_credentials, then update_account_connection wakes it!
    creds2
        .delete(&acct2.account_id, CredentialSlot::ImapPass)
        .expect("delete imap pass");
    // Drain any buffered IDLE cycle status events before waiting for MissingCredentials.
    while refresh_rx.try_recv().is_ok() {}
    core2
        .manual_sync(Some(acct2.account_id.clone()))
        .await
        .expect("trigger missing");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_missing = false;
    while !saw_missing && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await {
            Ok(Ok(RefreshSignal::SyncStatusChanged(s)))
                if s.account_id == acct2.account_id && s.missing_credentials =>
            {
                saw_missing = true;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => {}
        }
    }
    assert!(saw_missing, "must pause on MissingCredentials");

    core2
        .update_account_connection(UpdateAccountConnectionRequest {
            account_id: acct2.account_id.clone(),
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice@example.com"),
            imap_password: Some(SecretString::new("restored-imap")),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@example.com"),
            smtp_password: None,
        })
        .await
        .expect("update connection restores credentials");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while !recovered && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Online
            && !s.missing_credentials
        {
            recovered = true;
        }
    }
    assert!(
        recovered,
        "update_account_connection must wake MissingCredentials-paused worker"
    );

    core2.shutdown().await.expect("shutdown 2");
    let _ = std::fs::remove_dir_all(&root2);
}

#[tokio::test]
async fn worker_uidvalidity_rotation_hot_reload_sync_interval_and_manual_error_pause_work() {
    let (root, paths) = temp_paths("worker-uv-hotreload-manual");
    let creds = Arc::new(InMemoryCredentialStore::default());
    let now_ms = Timestamp::now().as_millisecond();
    let old_raw = b"From: a@example.com\r\nSubject: Old Epoch\r\nMessage-ID: <old-epoch@example.com>\r\n\r\nOld body";

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 100,
            special_use: None,
            messages: vec![MockMessage {
                uid: 50,
                internal_date_ms: now_ms - 1_000,
                size_bytes: old_raw.len() as u64,
                is_unread: true,
                is_starred: false,
                bodystructure: String::from("TEXT/PLAIN"),
                header_bytes: old_raw.to_vec(),
                rfc822_bytes: old_raw.to_vec(),
            }],
        },
    );
    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: true,
        ..Default::default()
    }));

    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(25),
        max_backoff: Duration::from_millis(50),
        max_idle_cycle: Duration::from_secs(5),
        poll_override: Some(Duration::from_millis(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        Arc::clone(&creds) as Arc<dyn CredentialStore>,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");
    let mut refresh_rx = core.subscribe_refresh();

    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");
    let acct_id = acct.account_id.clone();

    // 1. Wait for initial sync, then switch to Manual -> ManualPaused.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.initial_sync_completed
            {
                break;
            }
        }
    })
    .await
    .expect("initial sync completed");

    core.update_account_preferences(
        &acct_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Manual,
        },
    )
    .await
    .expect("switch to Manual");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::ManualPaused
            {
                break;
            }
        }
    })
    .await
    .expect("worker hot-reloads into ManualPaused");

    // 2. While Manual, simulate transient IMAP failure on ManualSync: must emit Offline and NOT retry in background.
    imap.state.lock().unwrap().fail_next_opens = 10;
    let opens_before_err = imap.state.lock().unwrap().session_opens;
    core.manual_sync(Some(acct_id.clone()))
        .await
        .expect("manual sync command sent");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::Offline
            {
                break;
            }
        }
    })
    .await
    .expect("Manual account emits Offline on failed ManualSync");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let opens_after_err = imap.state.lock().unwrap().session_opens;
    assert_eq!(
        opens_after_err,
        opens_before_err + 1,
        "Manual account must not background-retry after failed ManualSync"
    );
    imap.state.lock().unwrap().fail_next_opens = 0;

    // 3. Rotate UIDVALIDITY (100 -> 200) with a lower UID (10 < 50), then hot-reload Manual -> Minutes5.
    let new_raw = b"From: b@example.com\r\nSubject: New Epoch\r\nMessage-ID: <new-epoch@example.com>\r\n\r\nNew body";
    {
        let mut st = imap.state.lock().unwrap();
        st.folders.insert(
            String::from("INBOX"),
            MockFolder {
                uidvalidity: 200,
                special_use: None,
                messages: vec![MockMessage {
                    uid: 10,
                    internal_date_ms: now_ms - 500,
                    size_bytes: new_raw.len() as u64,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("TEXT/PLAIN"),
                    header_bytes: new_raw.to_vec(),
                    rfc822_bytes: new_raw.to_vec(),
                }],
            },
        );
    }

    core.update_account_preferences(
        &acct_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Minutes5,
        },
    )
    .await
    .expect("switch to Minutes5");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::Online
            {
                break;
            }
        }
    })
    .await
    .expect("worker hot-reloads from Manual -> Minutes5 and syncs Online");

    // Verify UIDVALIDITY rotation cleared old-epoch message and ingested lower UID 10 in epoch 200.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let rfc_ids: Vec<String> = conn
            .prepare("SELECT rfc_message_id FROM messages WHERE account_id = ?1")
            .unwrap()
            .query_map(rusqlite::params![acct_id.as_str()], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rfc_ids,
            vec![String::from("new-epoch@example.com")],
            "stale epoch message must be cleared and lower UID ingested"
        );
        let (uv, last_uid): (u32, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(uv, 200);
        assert_eq!(last_uid, Some(10));
    }

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn triage_thread_wakes_online_worker_and_ignores_manual_paused_and_backoff() {
    use crate::domain::{AccountPreferenceUpdate, ThreadTriageAction};

    let (root, paths) = temp_paths("triage-wake-worker");
    let now_ms = jiff::Timestamp::now().as_millisecond();

    // 1. Online IDLE worker wakes on CoreHandle::triage_thread.
    let mut state = MockImapState {
        supports_idle: true,
        ..Default::default()
    };
    state.folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 11,
            special_use: None,
            messages: vec![MockMessage {
                uid: 101,
                internal_date_ms: now_ms - 10_000,
                size_bytes: 120,
                is_unread: true,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: a@example.com\r\nSubject: Wake\r\nMessage-ID: <w1@example.com>\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: a@example.com\r\nSubject: Wake\r\nMessage-ID: <w1@example.com>\r\n\r\nHi".to_vec(),
            }],
        },
    );
    let imap = Arc::new(MockImapBackend::new(state));
    let smtp = Arc::new(OkSmtpBackend);
    let creds = Arc::new(InMemoryCredentialStore::default());
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(60),
        max_idle_cycle: Duration::from_secs(60),
        poll_override: Some(Duration::from_secs(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        creds,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        smtp,
        Arc::new(crate::service::NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");

    let mut refresh_rx = core.subscribe_refresh();
    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("WakeAcct"),
            from_email: String::from("u@example.com"),
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("u"),
            imap_password: SecretString::new("pw"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("u"),
            smtp_password: SecretString::new("pw"),
        })
        .await
        .expect("add account");

    // Wait for initial sync to finish and enter Online IDLE.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::Online
                && st.initial_sync_completed
            {
                break;
            }
        }
    })
    .await
    .expect("wait for online idle");

    let page = core
        .list_threads_page(crate::domain::ThreadListQuery {
            scope: crate::domain::MailboxScope::Account(acct.account_id.clone()),
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: None,
            offset: 0,
            limit: 10,
        })
        .await
        .expect("list threads");
    assert_eq!(page.rows.len(), 1);
    let tid = page.rows[0].thread_id.clone();

    // Triage while online -> wakes IDLE worker and triggers a Syncing cycle.
    let opens_before = imap.state.lock().unwrap().session_opens;
    core.triage_thread(
        &acct.account_id,
        &tid,
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(true),
    )
    .await
    .expect("triage set read");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::Syncing
            {
                break;
            }
        }
    })
    .await
    .expect("online worker must wake on triage");

    // Wait for cycle to return to Online.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::Online
            {
                break;
            }
        }
    })
    .await
    .expect("wait for online after wake");
    assert!(imap.state.lock().unwrap().session_opens >= opens_before);

    // 2. Switch to ManualPaused -> back-to-back WakePendingOps must NOT wake into IMAP sync.
    core.update_account_preferences(
        &acct.account_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Manual,
        },
    )
    .await
    .expect("set manual");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::ManualPaused
            {
                break;
            }
        }
    })
    .await
    .expect("wait for ManualPaused");

    let opens_manual = imap.state.lock().unwrap().session_opens;
    // Back-to-back triage actions while ManualPaused.
    core.triage_thread(
        &acct.account_id,
        &tid,
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await
    .expect("triage 1 while manual");
    core.triage_thread(
        &acct.account_id,
        &tid,
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(false),
    )
    .await
    .expect("triage 2 while manual");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        imap.state.lock().unwrap().session_opens,
        opens_manual,
        "back-to-back WakePendingOps must NOT wake ManualPaused account"
    );

    // 3. Switch back to 5m with failing opens -> worker enters Offline backoff (30s);
    //    WakePendingOps during backoff must be ignored (no extra session opens).
    imap.state.lock().unwrap().fail_next_opens = 10;
    core.update_account_preferences(
        &acct.account_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Minutes5,
        },
    )
    .await
    .expect("set 5m");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::Offline
            {
                break;
            }
        }
    })
    .await
    .expect("wait for offline backoff");

    let opens_backoff = imap.state.lock().unwrap().session_opens;
    core.triage_thread(
        &acct.account_id,
        &tid,
        StandardFolder::Inbox,
        ThreadTriageAction::SetRead(false),
    )
    .await
    .expect("triage while offline backoff");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        imap.state.lock().unwrap().session_opens,
        opens_backoff,
        "WakePendingOps must be ignored during offline backoff"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn triage_thread_wakes_non_idle_polling_worker() {
    use crate::domain::ThreadTriageAction;

    let (root, paths) = temp_paths("triage-wake-polling");
    let now_ms = jiff::Timestamp::now().as_millisecond();

    let mut state = MockImapState {
        supports_idle: false,
        ..Default::default()
    };
    state.folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 21,
            special_use: None,
            messages: vec![MockMessage {
                uid: 201,
                internal_date_ms: now_ms - 10_000,
                size_bytes: 120,
                is_unread: true,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: b@example.com\r\nSubject: PollWake\r\nMessage-ID: <pw1@example.com>\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: b@example.com\r\nSubject: PollWake\r\nMessage-ID: <pw1@example.com>\r\n\r\nHi".to_vec(),
            }],
        },
    );
    let imap = Arc::new(MockImapBackend::new(state));
    let smtp = Arc::new(OkSmtpBackend);
    let creds = Arc::new(InMemoryCredentialStore::default());
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(60),
        max_idle_cycle: Duration::from_secs(60),
        poll_override: Some(Duration::from_secs(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        creds,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        smtp,
        Arc::new(crate::service::NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");

    let mut refresh_rx = core.subscribe_refresh();
    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("PollAcct"),
            from_email: String::from("p@example.com"),
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("p"),
            imap_password: SecretString::new("pw"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("p"),
            smtp_password: SecretString::new("pw"),
        })
        .await
        .expect("add account");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
                && st.connectivity == SyncConnectivity::Online
                && st.initial_sync_completed
            {
                break;
            }
        }
    })
    .await
    .expect("wait for online polling wait");

    let page = core
        .list_threads_page(crate::domain::ThreadListQuery {
            scope: crate::domain::MailboxScope::Account(acct.account_id.clone()),
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: None,
            offset: 0,
            limit: 10,
        })
        .await
        .expect("list threads");
    assert_eq!(page.rows.len(), 1);
    let tid = page.rows[0].thread_id.clone();

    let opens_before = imap.state.lock().unwrap().session_opens;
    core.triage_thread(
        &acct.account_id,
        &tid,
        StandardFolder::Inbox,
        ThreadTriageAction::SetStarred(true),
    )
    .await
    .expect("triage online polling worker");

    let mut saw_syncing = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct.account_id
            {
                if st.connectivity == SyncConnectivity::Syncing {
                    saw_syncing = true;
                } else if saw_syncing && st.connectivity == SyncConnectivity::Online {
                    break;
                }
            }
        }
    })
    .await
    .expect("polling worker must wake immediately before poll_override elapses");
    assert!(
        imap.state.lock().unwrap().session_opens > opens_before,
        "polling worker must open a new sync session on WakePendingOps"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
