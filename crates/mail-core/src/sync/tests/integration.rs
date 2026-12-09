use super::*;

#[tokio::test]
async fn v1_to_v2_migration_and_startup_orphan_blob_gc_run_cleanly() {
    let (root, paths) = temp_paths("v1-to-v2-gc");
    paths.ensure_protected_dirs().expect("dirs");

    // Seed a real v1 database with one account.
    let acct_id = AccountId::new_v7();
    let ident_id = crate::domain::SenderIdentityId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v1 db");
        conn.execute_batch(MIGRATION_0001_INIT).expect("apply v1");
        conn.execute_batch("PRAGMA user_version = 1;").expect("v1");
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (?1, 'Legacy', 'custom', 'imap.example.com', 993, 'implicit_tls', 'u',
                      'smtp.example.com', 587, 'required_starttls', 'u', 0, 'sender_identity',
                      'manual', 1, '2026-01-01T00:00:00Z', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![acct_id.as_str()],
        )
        .expect("insert v1 account");
        conn.execute(
            "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
             VALUES (?1, ?2, 'Legacy', 'legacy@example.com', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![ident_id.as_str(), acct_id.as_str()],
        )
        .expect("insert v1 identity");
    }

    // Plant an orphan blob + leftover .part file before boot.
    let orphan_msg = MessageId::new_v7();
    let orphan_blob = paths
        .write_blob_atomic(&acct_id, &orphan_msg, "orphan-uuid-1", b"stale-bytes")
        .expect("write orphan blob");
    let orphan_part = orphan_blob.with_extension("part");
    std::fs::write(&orphan_part, b"partial").expect("write part");
    assert!(orphan_blob.exists());
    assert!(orphan_part.exists());

    let creds = Arc::new(InMemoryCredentialStore::default());
    creds
        .set(&acct_id, CredentialSlot::ImapPass, &SecretString::new("pw"))
        .unwrap();
    let imap = Arc::new(MockImapBackend::new(MockImapState::default()));
    let smtp = Arc::new(OkSmtpBackend);

    let core = CoreHandle::boot_with_ports(paths.clone(), creds, imap, smtp)
        .await
        .expect("boot upgrades v1 -> v2");

    // Pre-migration backup exists, orphan blobs were swept, account preserved.
    assert!(paths.db_backup_path().exists());
    assert!(
        !orphan_blob.exists(),
        "orphan .bin must be swept on startup"
    );
    assert!(
        !orphan_part.exists(),
        "orphan .part must be swept on startup"
    );

    let snap = core.snapshot().await.expect("snapshot");
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].account_id, acct_id);

    // Check schema version is 2 and worker priority slot enforces 1 permit.
    let version: u32 = {
        let conn = SyncConnection::open(paths.db_path()).expect("open upgraded db");
        conn.query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version")
    };
    assert_eq!(version, LATEST_SCHEMA_VERSION);

    let permit = core
        .sync_supervisor()
        .acquire_priority_slot(&acct_id)
        .await
        .expect("acquire 1 priority permit");
    let (_, avail_prio) = core
        .sync_supervisor()
        .socket_permits_snapshot(&acct_id)
        .await
        .expect("worker running");
    assert_eq!(avail_prio, 0);
    drop(permit);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn end_to_end_sync_ingests_windowed_messages_inline_blobs_and_merges_late_parent() {
    let (root, paths) = temp_paths("e2e-sync");
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;
    let old_120d = now_ms - 120 * 24 * 60 * 60 * 1000;

    let child_a_raw = concat!(
        "From: Bob <bob@example.com>\r\n",
        "Message-ID: <child-a@example.com>\r\n",
        "In-Reply-To: <parent@example.com>\r\n",
        "References: <parent@example.com>\r\n",
        "Subject: Re: Project\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n",
        "--rel\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Child A body\r\n",
        "--rel\r\n",
        "Content-Type: image/png; name=\"sig.png\"\r\n",
        "Content-ID: <sig@cid>\r\n",
        "Content-Disposition: inline\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "iVBORw0KGgo=\r\n",
        "--rel--\r\n"
    );
    let child_b_raw = concat!(
        "From: Carol <carol@example.com>\r\n",
        "Message-ID: <child-b@example.com>\r\n",
        "In-Reply-To: <parent@example.com>\r\n",
        "References: <parent@example.com>\r\n",
        "Subject: Re: Project\r\n\r\n",
        "Child B body\r\n"
    );
    let parent_raw = concat!(
        "From: Alice <alice@example.com>\r\n",
        "Message-ID: <parent@example.com>\r\n",
        "Subject: Project\r\n\r\n",
        "Root parent body\r\n"
    );
    let old_hdr = concat!(
        "From: Old <old@example.com>\r\n",
        "Message-ID: <old@example.com>\r\n",
        "Subject: Archive Note\r\n\r\n"
    );
    let huge_hdr = concat!(
        "From: Huge <huge@example.com>\r\n",
        "Message-ID: <huge@example.com>\r\n",
        "Subject: 30MB Video\r\n\r\n"
    );

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 100,
            special_use: None,
            messages: vec![
                MockMessage {
                    uid: 1,
                    internal_date_ms: ten_days_ago,
                    size_bytes: child_a_raw.len() as u64,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("(\"RELATED\")"),
                    header_bytes: child_a_raw.as_bytes().to_vec(),
                    rfc822_bytes: child_a_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 2,
                    internal_date_ms: ten_days_ago + 1000,
                    size_bytes: child_b_raw.len() as u64,
                    is_unread: true,
                    is_starred: true,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: child_b_raw.as_bytes().to_vec(),
                    rfc822_bytes: child_b_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 3,
                    internal_date_ms: ten_days_ago + 2000,
                    size_bytes: parent_raw.len() as u64,
                    is_unread: false,
                    is_starred: false,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: parent_raw.as_bytes().to_vec(),
                    rfc822_bytes: parent_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 4,
                    internal_date_ms: old_120d,
                    size_bytes: 512,
                    is_unread: false,
                    is_starred: false,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: old_hdr.as_bytes().to_vec(),
                    rfc822_bytes: old_hdr.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 5,
                    internal_date_ms: ten_days_ago + 3000,
                    size_bytes: 30 * 1024 * 1024,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("(\"VIDEO\" \"MP4\")"),
                    header_bytes: huge_hdr.as_bytes().to_vec(),
                    rfc822_bytes: Vec::new(),
                },
            ],
        },
    );
    folders.insert(
        String::from("ArchiveOld"),
        MockFolder {
            uidvalidity: 200,
            special_use: Some(SpecialUse::Archive),
            messages: vec![MockMessage {
                uid: 1,
                internal_date_ms: ten_days_ago,
                size_bytes: parent_raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: x@example.com\r\nMessage-ID: <arch1@example.com>\r\nSubject: OldArch\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: x@example.com\r\nMessage-ID: <arch1@example.com>\r\nSubject: OldArch\r\n\r\nOldArch body\r\n".to_vec(),
            }],
        },
    );
    folders.insert(
        String::from("ArchiveNew"),
        MockFolder {
            uidvalidity: 201,
            special_use: None,
            messages: vec![MockMessage {
                uid: 1,
                internal_date_ms: ten_days_ago,
                size_bytes: parent_raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: y@example.com\r\nMessage-ID: <arch2@example.com>\r\nSubject: NewArch\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: y@example.com\r\nMessage-ID: <arch2@example.com>\r\nSubject: NewArch\r\n\r\nNewArch body\r\n".to_vec(),
            }],
        },
    );
    folders.insert(
        String::from("Sent"),
        MockFolder {
            uidvalidity: 300,
            special_use: Some(SpecialUse::Sent),
            messages: Vec::new(),
        },
    );
    folders.insert(
        String::from("Drafts"),
        MockFolder {
            uidvalidity: 400,
            special_use: None,
            messages: vec![MockMessage {
                uid: 99,
                internal_date_ms: ten_days_ago,
                size_bytes: 64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"Subject: NeverSyncDraft\r\n\r\n".to_vec(),
                rfc822_bytes: b"Subject: NeverSyncDraft\r\n\r\nDraft\r\n".to_vec(),
            }],
        },
    );

    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: false,
        ..Default::default()
    }));
    let creds = Arc::new(InMemoryCredentialStore::default());
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(80),
        max_idle_cycle: Duration::from_millis(100),
        poll_override: Some(Duration::from_secs(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        creds,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        smtp,
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");

    let mut ctrl_rx = core.take_control_receiver().await.expect("control rx");
    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");

    // Wait for lossless InitialSyncCompleted and ThreadMerged events.
    let mut saw_initial = false;
    let mut saw_merge = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (!saw_initial || !saw_merge) && tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ctrl_rx.recv()).await
        {
            match ev {
                CoreEvent::InitialSyncCompleted(id) if id == acct.account_id => saw_initial = true,
                CoreEvent::ThreadMerged {
                    account_id,
                    merged_thread_ids,
                    ..
                } if account_id == acct.account_id => {
                    assert_eq!(merged_thread_ids.len(), 1);
                    saw_merge = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_initial, "must emit lossless InitialSyncCompleted");
    assert!(saw_merge, "must emit lossless ThreadMerged for late parent");

    // Inspect SQLite: verify Drafts never synced, 30MB & >90d are HeadersOnly, inline blob exists on disk,
    // and Child A + Child B + Parent P share one thread_id.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let drafts_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'Drafts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(drafts_count, 0, "remote Drafts must never be synced");

        let merged_threads: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE rfc_message_id IN ('child-a@example.com', 'child-b@example.com', 'parent@example.com')",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            merged_threads.len(),
            1,
            "all 3 messages must share surviving thread_id"
        );

        let old_state: String = conn
            .query_row(
                "SELECT body_state FROM messages WHERE rfc_message_id = 'old@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_state, "HeadersOnly");

        let huge_state: String = conn
            .query_row(
                "SELECT body_state FROM messages WHERE rfc_message_id = 'huge@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(huge_state, "HeadersOnly");

        // Worker must never invoke uid_fetch_rfc822 for >90d (UID 4) or >25 MB (UID 5) messages.
        let rfc822_uids = imap.state.lock().unwrap().fetch_rfc822_uids.clone();
        assert!(
            rfc822_uids.contains(&1) && rfc822_uids.contains(&2) && rfc822_uids.contains(&3),
            "expected recent <=25 MB UIDs 1, 2, 3 in fetch_rfc822_uids, got {rfc822_uids:?}"
        );
        assert!(
            !rfc822_uids.contains(&4) && !rfc822_uids.contains(&5),
            "UID 4 (>90d) and UID 5 (30 MB) must never be passed to uid_fetch_rfc822: {rfc822_uids:?}"
        );

        let (msg_id, blob_uuid): (String, String) = conn
            .query_row(
                "SELECT message_id, blob_uuid FROM attachments WHERE content_id = 'sig@cid' AND blob_state = 'Cached'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let blob_file = paths.blob_path(
            &acct.account_id,
            &MessageId::parse(&msg_id).unwrap(),
            &blob_uuid,
        );
        assert!(blob_file.exists(), "inline cid blob must exist on disk");
    }

    // Verify collision rejection and Inbox non-remappability.
    let inbox_err = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Inbox,
                remote_folder_name: Some(String::from("ArchiveNew")),
            },
        )
        .await
        .expect_err("Inbox cannot be remapped");
    assert_eq!(
        inbox_err,
        CoreError::Validation("Inbox mapping cannot be changed")
    );

    let collision_err = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Archive,
                remote_folder_name: Some(String::from("Sent")),
            },
        )
        .await
        .expect_err("colliding override must be rejected");
    assert_eq!(
        collision_err,
        CoreError::Validation("Folder already mapped")
    );

    // Valid Archive remap clears ArchiveOld rows and hot-reloads worker to sync ArchiveNew.
    core.update_account_preferences(
        &acct.account_id,
        AccountPreferenceUpdate::SetFolderMapping {
            standard_folder: StandardFolder::Archive,
            remote_folder_name: Some(String::from("ArchiveNew")),
        },
    )
    .await
    .expect("remap Archive -> ArchiveNew");

    // Wait briefly for hot-reloaded worker to ingest ArchiveNew.
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let new_arch: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'ArchiveNew'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let old_arch: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'ArchiveOld'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if new_arch == 1 && old_arch == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "remap did not clear ArchiveOld ({old_arch}) and sync ArchiveNew ({new_arch})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Trigger repeated ManualSyncs and verify zero duplicate message rows.
    core.manual_sync(Some(acct.account_id.clone()))
        .await
        .expect("manual sync 1");
    core.manual_sync(Some(acct.account_id.clone()))
        .await
        .expect("manual sync 2");
    tokio::time::sleep(Duration::from_millis(120)).await;
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let inbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_count, 5, "ManualSync must not duplicate messages");
    }

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn headers_only_upgrade_uidvalidity_reset_and_thread_aggregates_on_remap_work() {
    let (root, paths) = temp_paths("upgrade-uidv-agg");
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;

    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let acct_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("T"),
            identity_display_name: String::from("T"),
            from_email: String::from("t@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("t"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("t"),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert acct");

    // 1. Ingest HeadersOnly message (UID 50), then upgrade HeadersOnly -> Cached with attachment + inline blob.
    let raw_hdr =
        b"From: a@example.com\r\nMessage-ID: <u50@example.com>\r\nSubject: UpgradeMe\r\n\r\n";
    let hdr_msg = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 50,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: 1024,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: raw_hdr.to_vec(),
            header_only: true,
        },
        now_ms,
    );
    let original_msg_id = hdr_msg.message_id.clone();
    store
        .ingest_parsed_messages(&acct_id, vec![hdr_msg])
        .await
        .expect("ingest hdr");

    let full_raw = concat!(
        "From: a@example.com\r\n",
        "Message-ID: <u50@example.com>\r\n",
        "Subject: UpgradeMe\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n",
        "--m\r\nContent-Type: text/plain\r\n\r\nUpgraded body\r\n",
        "--m\r\nContent-Type: image/png; name=\"i.png\"\r\nContent-ID: <i@cid>\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n",
        "--m--\r\n"
    );
    let full_msg = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 50,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: full_raw.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: full_raw.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    let existing = store
        .lookup_existing_messages_by_uid(&acct_id, "INBOX", 10, &[50])
        .await
        .expect("lookup");
    assert_eq!(
        existing.get(&50),
        Some(&(
            original_msg_id.clone(),
            BodyState::HeadersOnly,
            Some(String::from("u50@example.com"))
        ))
    );
    let inline_uuid = full_msg.attachments[0].blob_uuid.clone().expect("uuid");
    paths
        .write_blob_atomic(
            &acct_id,
            &original_msg_id,
            &inline_uuid,
            full_msg.attachments[0].inline_bytes.as_ref().unwrap(),
        )
        .expect("write blob under original_msg_id");
    store
        .ingest_parsed_messages(&acct_id, vec![full_msg])
        .await
        .expect("upgrade to cached");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (state, att_count): (String, i64) = conn
            .query_row(
                "SELECT m.body_state, (SELECT COUNT(*) FROM attachments a WHERE a.message_id = m.message_id) \
                 FROM messages m WHERE m.message_id = ?1",
                rusqlite::params![original_msg_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "Cached");
        assert_eq!(
            att_count, 1,
            "HeadersOnly -> Cached upgrade must insert attachments"
        );
    }

    // 2. Thread aggregates exclude Trash when non-disposal message exists, and recompute on remap clear.
    let trash_reply = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Trash,
            remote_folder_name: String::from("Trash"),
            uidvalidity: 20,
            uid: 1,
            internal_date_ms: Some(ten_days_ago + 5000),
            size_bytes: 128,
            is_unread: false,
            is_starred: true,
            bodystructure_json: None,
            raw_bytes: b"From: b@example.com\r\nMessage-ID: <t1@example.com>\r\nIn-Reply-To: <u50@example.com>\r\nSubject: Re: UpgradeMe\r\n\r\nTrashed\r\n".to_vec(),
            header_only: false,
        },
        now_ms,
    );
    let sent_reply = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Sent,
            remote_folder_name: String::from("SentOld"),
            uidvalidity: 30,
            uid: 1,
            internal_date_ms: Some(ten_days_ago + 9000),
            size_bytes: 128,
            is_unread: false,
            is_starred: true,
            bodystructure_json: None,
            raw_bytes: b"From: t@example.com\r\nMessage-ID: <s1@example.com>\r\nIn-Reply-To: <u50@example.com>\r\nSubject: Re: UpgradeMe\r\n\r\nSent reply\r\n".to_vec(),
            header_only: false,
        },
        now_ms,
    );
    store
        .ingest_parsed_messages(&acct_id, vec![trash_reply, sent_reply])
        .await
        .expect("ingest replies");

    // Non-disposal message_count = 2 (INBOX + SentOld), starred = 1 (from SentOld, not Trash).
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (msg_count, is_starred): (i64, i64) = conn
            .query_row(
                "SELECT message_count, is_starred FROM threads WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(msg_count, 2);
        assert_eq!(is_starred, 1);
    }

    // Clear SentOld (e.g., on remap or UIDVALIDITY reset): rows with an rfc_message_id are detached,
    // then the post-fetch purge drops unrebound rows -> surviving thread recomputes to count=1, is_starred=0.
    store
        .clear_folder_messages_for_uidvalidity_reset(&acct_id, "SentOld")
        .await
        .expect("clear SentOld");
    let purged = store
        .purge_detached_folder_messages(&acct_id, "SentOld")
        .await
        .expect("purge detached SentOld");
    assert_eq!(
        purged.len(),
        1,
        "unrebound detached SentOld row must be purged"
    );
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (msg_count, is_starred): (i64, i64) = conn
            .query_row(
                "SELECT message_count, is_starred FROM threads WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            msg_count, 1,
            "surviving thread must recompute message_count"
        );
        assert_eq!(is_starred, 0, "surviving thread must recompute is_starred");
    }

    // 3. UIDVALIDITY reset overwrites last_synced_uid directly (None for empty mailbox, no COALESCE).
    store
        .persist_folder_discovery(
            &acct_id,
            ProviderKind::Custom,
            vec![RemoteMailbox {
                name: String::from("INBOX"),
                special_use: None,
                selectable: true,
            }],
        )
        .await
        .expect("persist discovery");
    store
        .update_folder_sync_cursor(&acct_id, StandardFolder::Inbox, 10, Some(50), false)
        .await
        .expect("set cursor 50");
    store
        .update_folder_sync_cursor(&acct_id, StandardFolder::Inbox, 11, None, true)
        .await
        .expect("uidvalidity reset clears cursor");
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (uv, last_uid): (u32, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(uv, 11);
        assert_eq!(
            last_uid, None,
            "UIDVALIDITY reset to empty mailbox must clear last_synced_uid"
        );
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn references_json_only_late_parent_merge_and_duplicate_root_rfc_message_id_work() {
    let (root, paths) = temp_paths("refs-json-and-dup-root");
    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let now_ms = Timestamp::now().as_millisecond();

    let acct_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("Refs"),
            identity_display_name: String::from("Refs"),
            from_email: String::from("refs@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("refs@example.com"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("refs@example.com"),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert account");

    // 1. Two descendants whose In-Reply-To points to different intermediates (not the root),
    //    referencing the root ONLY via `References` with LIKE metacharacters `_` and `%`.
    let raw_desc_1 = b"From: a@example.com\r\nSubject: Re: Deep\r\nMessage-ID: <desc1@example.com>\r\nIn-Reply-To: <mid1@example.com>\r\nReferences: <root_100%@example.com> <mid1@example.com>\r\n\r\nDesc 1";
    let raw_desc_2 = b"From: b@example.com\r\nSubject: Re: Deep\r\nMessage-ID: <desc2@example.com>\r\nIn-Reply-To: <mid2@example.com>\r\nReferences: <root_100%@example.com> <mid2@example.com>\r\n\r\nDesc 2";
    // Decoy message with similar-looking ID that must NOT match unescaped LIKE wildcards.
    let raw_decoy = b"From: c@example.com\r\nSubject: Decoy\r\nMessage-ID: <decoy@example.com>\r\nReferences: <rootX100ZZ@example.com>\r\n\r\nDecoy";
    let raw_root =
        b"From: r@example.com\r\nSubject: Deep\r\nMessage-ID: <root_100%@example.com>\r\n\r\nRoot";

    let parse_msg = |sf: StandardFolder, remote: &str, uid: u32, raw: &[u8]| {
        parse_imap_message(
            &RawImapMessage {
                standard_folder: sf,
                remote_folder_name: String::from(remote),
                uidvalidity: 1,
                uid,
                internal_date_ms: Some(now_ms),
                size_bytes: raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure_json: None,
                raw_bytes: raw.to_vec(),
                header_only: false,
            },
            now_ms,
        )
    };

    store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                parse_msg(StandardFolder::Inbox, "INBOX", 1, raw_desc_1),
                parse_msg(StandardFolder::Inbox, "INBOX", 2, raw_desc_2),
                parse_msg(StandardFolder::Inbox, "INBOX", 3, raw_decoy),
            ],
        )
        .await
        .expect("ingest descendants and decoy");

    // A live local draft and a pending outbox item are attached to one absorbed thread before
    // the late parent arrives.
    let draft_id = crate::domain::DraftId::new_v7();
    let outbox_id = crate::domain::OutboxId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db for draft");
        let desc_tid: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'desc1@example.com'",
                [],
                |row| row.get(0),
            )
            .expect("descendant thread");
        conn.execute(
            "INSERT INTO local_drafts (
                draft_id, account_id, thread_id, draft_kind, subject, body_text,
                updated_at, updated_at_ms
             ) VALUES (?1, ?2, ?3, 'Composer', 'Draft', 'Body', '2026-12-01T00:00:00Z', 1000)",
            rusqlite::params![draft_id.as_str(), acct_id.as_str(), desc_tid],
        )
        .expect("insert draft");
        conn.execute(
            "INSERT INTO outbox_items (
                outbox_id, account_id, thread_id, sender_identity_id, from_display_name,
                from_email, rfc_message_id, subject, to_addrs, cc_addrs, bcc_addrs, state,
                error_code, error_class, eml_blob_path, attachments_json, created_at,
                created_at_ms, updated_at, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, NULL, 'Refs', 'refs@example.com', 'pending@example.com',
                'Pending', '[\"to@example.com\"]', '[]', '[]', 'pending', NULL, NULL,
                'outbox_blobs/refs/pending/sent.eml', '[]', '2026-12-01T00:00:00Z', 1000,
                '2026-12-01T00:00:00Z', 1000
             )",
            rusqlite::params![outbox_id.as_str(), acct_id.as_str(), desc_tid],
        )
        .expect("insert outbox row");
    }

    // Ingest late-arriving root: must merge desc1 + desc2 via references_json, NOT decoy.
    store
        .ingest_parsed_messages(
            &acct_id,
            vec![parse_msg(StandardFolder::Inbox, "INBOX", 4, raw_root)],
        )
        .await
        .expect("ingest late root");

    // 2. Duplicate standalone root email in two mapped folders (INBOX + Archive) with identical rfc_message_id.
    let raw_standalone =
        b"From: s@example.com\r\nSubject: Standalone\r\nMessage-ID: <solo@example.com>\r\n\r\nSolo";
    store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                parse_msg(StandardFolder::Inbox, "INBOX", 10, raw_standalone),
                parse_msg(StandardFolder::Archive, "Archive", 10, raw_standalone),
            ],
        )
        .await
        .expect("ingest duplicate root across folders");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let merged_tids: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE rfc_message_id IN ('desc1@example.com', 'desc2@example.com', 'root_100%@example.com')",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            merged_tids.len(),
            1,
            "desc1, desc2, and late root must share one thread"
        );

        let decoy_tid: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'decoy@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            decoy_tid, merged_tids[0],
            "decoy with similar LIKE pattern must not merge into root_100% thread"
        );

        let solo_tids: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM messages WHERE rfc_message_id = 'solo@example.com'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            solo_tids.len(),
            1,
            "duplicate standalone root across INBOX and Archive must share one thread"
        );

        let draft_thread: String = conn
            .query_row(
                "SELECT thread_id FROM local_drafts WHERE draft_id = ?1",
                rusqlite::params![draft_id.as_str()],
                |row| row.get(0),
            )
            .expect("draft survives merge");
        assert_eq!(
            draft_thread, merged_tids[0],
            "local draft must be reparented onto the surviving thread"
        );

        let outbox_thread: String = conn
            .query_row(
                "SELECT thread_id FROM outbox_items WHERE outbox_id = ?1",
                rusqlite::params![outbox_id.as_str()],
                |row| row.get(0),
            )
            .expect("outbox row survives merge");
        assert_eq!(
            outbox_thread, merged_tids[0],
            "pending outbox item must be reparented onto the surviving thread"
        );
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quick_reply_thread_merge_demotes_older_draft_without_unique_index_failure() {
    let (root, paths) = temp_paths("quick-reply-merge");
    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let now_ms = Timestamp::now().as_millisecond();
    let acct_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("Merge"),
            identity_display_name: String::from("Merge"),
            from_email: String::from("merge@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("merge@example.com"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("merge@example.com"),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert account");

    let raw_a = b"From: a@example.com\r\nSubject: Re: Merge\r\nMessage-ID: <qr-a@example.com>\r\nReferences: <qr-root@example.com>\r\n\r\nA";
    let raw_b = b"From: b@example.com\r\nSubject: Re: Merge\r\nMessage-ID: <qr-b@example.com>\r\nReferences: <qr-root@example.com>\r\n\r\nB";
    let raw_root =
        b"From: r@example.com\r\nSubject: Merge\r\nMessage-ID: <qr-root@example.com>\r\n\r\nRoot";
    let parse_msg = |remote: &str, uid: u32, raw: &[u8]| {
        parse_imap_message(
            &RawImapMessage {
                standard_folder: StandardFolder::Inbox,
                remote_folder_name: String::from(remote),
                uidvalidity: 1,
                uid,
                internal_date_ms: Some(now_ms),
                size_bytes: raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure_json: None,
                raw_bytes: raw.to_vec(),
                header_only: false,
            },
            now_ms,
        )
    };

    store
        .ingest_parsed_messages(
            &acct_id,
            vec![parse_msg("INBOX", 1, raw_a), parse_msg("INBOX", 2, raw_b)],
        )
        .await
        .expect("ingest split threads");

    let older_id = crate::domain::DraftId::new_v7();
    let newer_id = crate::domain::DraftId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let thread_a: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'qr-a@example.com'",
                [],
                |row| row.get(0),
            )
            .expect("thread a");
        let thread_b: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'qr-b@example.com'",
                [],
                |row| row.get(0),
            )
            .expect("thread b");
        assert_ne!(thread_a, thread_b, "split threads must start apart");
        for (draft_id, thread_id, updated_at_ms, body) in [
            (&older_id, &thread_a, 1000_i64, "older"),
            (&newer_id, &thread_b, 2000_i64, "newer"),
        ] {
            conn.execute(
                "INSERT INTO local_drafts (
                    draft_id, account_id, thread_id, draft_kind, subject, body_text,
                    updated_at, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 'QuickReply', 'Re: Merge', ?4, '2026-12-01T00:00:00Z', ?5)",
                rusqlite::params![
                    draft_id.as_str(),
                    acct_id.as_str(),
                    thread_id,
                    body,
                    updated_at_ms,
                ],
            )
            .expect("insert quick reply");
        }
    }

    let outcome = store
        .ingest_parsed_messages(&acct_id, vec![parse_msg("INBOX", 3, raw_root)])
        .await
        .expect("late parent merge must not hit the unique index");
    assert_eq!(outcome.merges.len(), 1);

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let survivor: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'qr-a@example.com'",
                [],
                |row| row.get(0),
            )
            .expect("survivor thread");
        let rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT draft_id, draft_kind, thread_id FROM local_drafts \
                 ORDER BY updated_at_ms",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2, "both drafts must survive the merge");
        assert!(
            rows.iter().all(|(_, _, thread_id)| thread_id == &survivor),
            "every draft must move to the surviving thread"
        );
        assert_eq!(rows[0].0, older_id.as_str());
        assert_eq!(rows[0].1, "Composer", "older QuickReply must be demoted");
        assert_eq!(rows[1].0, newer_id.as_str());
        assert_eq!(rows[1].1, "QuickReply", "newest QuickReply must win");
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mixed_case_jwz_detached_rebind_sent_adoption_and_outbox_reconciliation_work() {
    let (root, paths) = temp_paths("mixed-case-sync-reconcile");
    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let acct_id = AccountId::new_v7();
    let now_ms = Timestamp::now().as_millisecond();

    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("Gmail"),
            identity_display_name: String::from("Me"),
            from_email: String::from("me@gmail.com"),
            provider_kind: ProviderKind::Gmail,
            imap_host: String::from("imap.gmail.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("me@gmail.com"),
            smtp_host: String::from("smtp.gmail.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("me@gmail.com"),
            auto_saves_sent: true,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Manual,
            notifications_enabled: true,
        })
        .await
        .expect("insert account");

    let local_sent_tid = ThreadId::new_v7();
    let local_sent_mid = MessageId::new_v7();
    let detached_sent_mid = MessageId::new_v7();
    let outbox_id = crate::domain::OutboxId::new_v7();

    // Seed:
    // 1. Local uid-less Sent row with mixed-case rfc_message_id and local timestamp (now_ms - 5000).
    // 2. Detached Sent row (remote_folder_name = '[Gmail]/Sent Mail', uid = NULL) with mixed-case ID + pending op.
    // 3. Uncertain outbox row with mixed-case ID.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 'Mixed', 'Local', '2026-12-01T00:00:00Z', ?3, 0, 0, 1, ?3, ?3)",
            rusqlite::params![local_sent_tid.as_str(), acct_id.as_str(), now_ms - 5000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                remote_folder_name, uidvalidity, uid, rfc_message_id,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes, is_unread, is_starred,
                has_attachments, body_state, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, 'sent', NULL, NULL, NULL, 'SentRoot@Gmail.COM',
                'Me', 'me@gmail.com', 'Mixed', 'Local', '2026-12-01T00:00:00Z', ?4, 32,
                0, 0, 0, 'Cached', ?4, ?4
             )",
            rusqlite::params![
                local_sent_mid.as_str(),
                acct_id.as_str(),
                local_sent_tid.as_str(),
                now_ms - 5000
            ],
        )
        .unwrap();
        let det_tid = ThreadId::new_v7();
        conn.execute(
            "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 'Det', '', '2026-12-01T00:00:00Z', ?3, 0, 0, 1, ?3, ?3)",
            rusqlite::params![det_tid.as_str(), acct_id.as_str(), now_ms - 4000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                remote_folder_name, uidvalidity, uid, rfc_message_id,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes, is_unread, is_starred,
                has_attachments, body_state, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, 'sent', '[Gmail]/Sent Mail', NULL, NULL, 'DetachedSent@Gmail.COM',
                'Me', 'me@gmail.com', 'Det', '', '2026-12-01T00:00:00Z', ?4, 32,
                0, 0, 0, 'Cached', ?4, ?4
             )",
            rusqlite::params![
                detached_sent_mid.as_str(),
                acct_id.as_str(),
                det_tid.as_str(),
                now_ms - 4000
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
                source_uid, rfc_message_id, op_type, payload, created_at_ms) \
             VALUES (?1, ?2, '[Gmail]/Sent Mail', NULL, NULL, 'DetachedSent@Gmail.COM', 'set_starred', 'true', ?3)",
            rusqlite::params![acct_id.as_str(), detached_sent_mid.as_str(), now_ms - 4000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO outbox_items (
                outbox_id, account_id, from_display_name, from_email, rfc_message_id, state,
                eml_blob_path, created_at, created_at_ms, updated_at, updated_at_ms
             ) VALUES (?1, ?2, 'Me', 'Me@Gmail.COM', 'OutboxMixed@Gmail.COM', 'uncertain', \
                'sent.eml', '2026-12-01T00:00:00Z', ?3, '2026-12-01T00:00:00Z', ?3)",
            rusqlite::params![outbox_id.as_str(), acct_id.as_str(), now_ms - 3000],
        )
        .unwrap();
    }

    // Verify covering-index case-insensitive lookup_detached_messages_by_rfc_id & seen_rfc_message_ids.
    let detached_map = store
        .lookup_detached_messages_by_rfc_id(
            &acct_id,
            "[Gmail]/Sent Mail",
            &[String::from("detachedsent@gmail.com")],
        )
        .await
        .expect("lookup detached");
    assert_eq!(
        detached_map.get("detachedsent@gmail.com"),
        Some(&(detached_sent_mid.clone(), BodyState::Cached))
    );
    let seen = store
        .seen_rfc_message_ids(&acct_id, &[String::from("sentroot@gmail.com")])
        .await
        .expect("seen rfc ids");
    assert!(seen.contains("sentroot@gmail.com"));

    let server_ts = now_ms - 1000;
    let parse_with = |folder: StandardFolder, remote: &str, uid: u32, ts: i64, raw: &[u8]| {
        parse_imap_message(
            &RawImapMessage {
                standard_folder: folder,
                remote_folder_name: String::from(remote),
                uidvalidity: 10,
                uid,
                internal_date_ms: Some(ts),
                size_bytes: raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure_json: None,
                raw_bytes: raw.to_vec(),
                header_only: false,
            },
            now_ms,
        )
    };

    let synced_sent = parse_with(
        StandardFolder::Sent,
        "[Gmail]/Sent Mail",
        70,
        server_ts,
        b"From: me@gmail.com\r\nSubject: Mixed\r\nMessage-ID: <sentroot@gmail.com>\r\n\r\nBody",
    );
    let synced_allmail = parse_with(
        StandardFolder::Archive,
        "[Gmail]/All Mail",
        71,
        server_ts,
        b"From: me@gmail.com\r\nSubject: Mixed\r\nMessage-ID: <SENTROOT@GMAIL.COM>\r\n\r\nBody",
    );
    let synced_reply_irt = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        72,
        server_ts + 100,
        b"From: bob@example.com\r\nSubject: Re: Mixed\r\nMessage-ID: <reply1@example.com>\r\nIn-Reply-To: <SentRoot@Gmail.COM>\r\n\r\nHi",
    );
    let synced_child_refs = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        73,
        server_ts + 200,
        b"From: bob@example.com\r\nSubject: Re: Late\r\nMessage-ID: <child-refs@example.com>\r\nReferences: <LateParent@Gmail.COM>\r\n\r\nChild",
    );
    let synced_late_parent = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        74,
        server_ts - 500,
        b"From: alice@example.com\r\nSubject: Late\r\nMessage-ID: <lateparent@gmail.com>\r\n\r\nParent",
    );
    let synced_detached_sent = parse_with(
        StandardFolder::Sent,
        "[Gmail]/Sent Mail",
        88,
        server_ts,
        b"From: me@gmail.com\r\nSubject: Det\r\nMessage-ID: <detachedsent@gmail.com>\r\n\r\nDet",
    );
    let synced_outbox_sent = parse_with(
        StandardFolder::Sent,
        "[Gmail]/Sent Mail",
        89,
        server_ts,
        b"From: me@gmail.com\r\nSubject: Ob\r\nMessage-ID: <outboxmixed@gmail.com>\r\n\r\nOb",
    );

    let outcome = store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                synced_sent,
                synced_allmail,
                synced_reply_irt,
                synced_child_refs,
                synced_late_parent,
                synced_detached_sent,
                synced_outbox_sent,
            ],
        )
        .await
        .expect("ingest batch");
    assert!(
        outcome.rebound_pending_ops,
        "ECH-6: detached mixed-case Sent row must hit find_detached_message_sync and rebind pending_ops"
    );
    assert_eq!(
        outcome.reconciled_outbox_ids,
        vec![outbox_id],
        "VG-2: mixed-case uncertain outbox row reconciled on Sent ingest"
    );

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        // Verify adopt_local_sent_sync aligned rfc_message_id and received_at_ms to server values.
        let (adopted_rfc, adopted_ts, adopted_uid): (String, i64, Option<u32>) = conn
            .query_row(
                "SELECT rfc_message_id, received_at_ms, uid FROM messages WHERE message_id = ?1",
                rusqlite::params![local_sent_mid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(adopted_rfc, "sentroot@gmail.com");
        assert_eq!(adopted_ts, server_ts);
        assert_eq!(adopted_uid, Some(70));

        // Verify Sent + All Mail + mixed-case In-Reply-To all share local_sent_tid.
        let distinct_threads: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT thread_id) FROM messages \
                 WHERE LOWER(rfc_message_id) IN ('sentroot@gmail.com', 'reply1@example.com')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            distinct_threads, 1,
            "mixed-case Sent + All Mail + reply stay in one thread"
        );

        // Verify mixed-case References late-parent merge.
        let late_threads: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT thread_id) FROM messages \
                 WHERE LOWER(rfc_message_id) IN ('child-refs@example.com', 'lateparent@gmail.com')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            late_threads, 1,
            "mixed-case references_json late parent merges cleanly"
        );

        // Verify ECH-6 pending_op on detached Sent row got rebound to UID 88.
        let op_uid: Option<u32> = conn
            .query_row(
                "SELECT source_uid FROM pending_ops WHERE message_id = ?1",
                rusqlite::params![detached_sent_mid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(op_uid, Some(88));
    }

    // Gap 4: In-Reply-To-only (NO References header) mixed-case late-parent threading:
    // (a) pre-existing DB child then parent in later batch; (b) intra-batch child then parent in same batch.
    let db_child_irt = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        90,
        server_ts + 300,
        b"From: bob@example.com\r\nSubject: Re: IrtDb\r\nMessage-ID: <irt-db-child@example.com>\r\nIn-Reply-To: <LateIrtDb@Gmail.COM>\r\n\r\nDbChild",
    );
    store
        .ingest_parsed_messages(&acct_id, vec![db_child_irt])
        .await
        .expect("ingest db child");
    let db_parent_irt = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        91,
        server_ts + 250,
        b"From: alice@example.com\r\nSubject: IrtDb\r\nMessage-ID: <lateirtdb@gmail.com>\r\n\r\nDbParent",
    );
    let batch_child_irt = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        92,
        server_ts + 400,
        b"From: bob@example.com\r\nSubject: Re: IrtBatch\r\nMessage-ID: <irt-batch-child@example.com>\r\nIn-Reply-To: <LateIrtBatch@Gmail.COM>\r\n\r\nBatchChild",
    );
    let batch_parent_irt = parse_with(
        StandardFolder::Inbox,
        "INBOX",
        93,
        server_ts + 350,
        b"From: alice@example.com\r\nSubject: IrtBatch\r\nMessage-ID: <lateirtbatch@gmail.com>\r\n\r\nBatchParent",
    );

    // Gap 5: `find_local_sent_sync` must reject a detached Sent row from a different `'LegacySent'` folder.
    let legacy_sent_mid = MessageId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let legacy_tid = ThreadId::new_v7();
        conn.execute(
            "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 'Legacy', '', '2026-12-01T00:00:00Z', ?3, 0, 0, 1, ?3, ?3)",
            rusqlite::params![legacy_tid.as_str(), acct_id.as_str(), now_ms - 2000],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                remote_folder_name, uidvalidity, uid, rfc_message_id,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes, is_unread, is_starred,
                has_attachments, body_state, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, 'sent', 'LegacySent', NULL, NULL, 'legacy-sent@example.com',
                'Me', 'me@gmail.com', 'Legacy', '', '2026-12-01T00:00:00Z', ?4, 32,
                0, 0, 0, 'Cached', ?4, ?4
             )",
            rusqlite::params![
                legacy_sent_mid.as_str(),
                acct_id.as_str(),
                legacy_tid.as_str(),
                now_ms - 2000
            ],
        )
        .unwrap();
    }
    let synced_new_sent = parse_with(
        StandardFolder::Sent,
        "[Gmail]/Sent Mail",
        94,
        server_ts,
        b"From: me@gmail.com\r\nSubject: Legacy\r\nMessage-ID: <legacy-sent@example.com>\r\n\r\nNewSent",
    );

    store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                db_parent_irt,
                batch_child_irt,
                batch_parent_irt,
                synced_new_sent,
            ],
        )
        .await
        .expect("ingest late-parent and legacy-sent checks");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let db_irt_threads: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT thread_id) FROM messages \
                 WHERE LOWER(rfc_message_id) IN ('irt-db-child@example.com', 'lateirtdb@gmail.com')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            db_irt_threads, 1,
            "In-Reply-To-only mixed-case late parent must merge with pre-existing DB child"
        );
        let batch_irt_threads: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT thread_id) FROM messages \
                 WHERE LOWER(rfc_message_id) IN ('irt-batch-child@example.com', 'lateirtbatch@gmail.com')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            batch_irt_threads, 1,
            "In-Reply-To-only mixed-case late parent must merge with intra-batch child"
        );
        let legacy_row: (Option<String>, Option<u32>) = conn
            .query_row(
                "SELECT remote_folder_name, uid FROM messages WHERE message_id = ?1",
                rusqlite::params![legacy_sent_mid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            legacy_row,
            (Some(String::from("LegacySent")), None),
            "find_local_sent_sync must not adopt a detached Sent row from LegacySent"
        );
        let new_sent_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages \
                 WHERE remote_folder_name = '[Gmail]/Sent Mail' AND uid = 94",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_sent_count, 1);
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn post_loop_vanished_uid_prune_preserves_moved_threads_empties_folders_and_honors_safety_guards()
 {
    use super::replay::{Harness, fast_timing, mock_msg, mock_state, rows_for};
    use crate::domain::DraftId;

    let mut state = mock_state(
        vec![
            mock_msg(10, Some("move-me@example.com"), "MoveMe", false),
            mock_msg(11, Some("keep-pending@example.com"), "KeepPending", true),
            mock_msg(12, Some("vanish-me@example.com"), "VanishMe", false),
        ],
        true,
    );
    state.supports_move = true;
    let mut h = Harness::boot(
        "post-loop-prune",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    let conn = h.db();
    let move_tid: String = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE rfc_message_id = 'move-me@example.com'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let move_mid = rows_for(&conn, "move-me@example.com")[0].0.clone();
    let keep_mid = rows_for(&conn, "keep-pending@example.com")[0].0.clone();
    let vanish_mid = rows_for(&conn, "vanish-me@example.com")[0].0.clone();

    // Seed a local draft on `move_tid`, a blob file on `vanish_mid`, a detached uid=NULL row in INBOX,
    // and a deferred pending_op protecting `keep_mid`.
    let draft_id = DraftId::new_v7();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        rusqlite::params![draft_id.as_str(), h.acct_id.as_str(), move_tid],
    )
    .unwrap();
    let detached_mid = MessageId::new_v7();
    conn.execute(
        "INSERT INTO messages (
            message_id, account_id, thread_id, standard_folder,
            remote_folder_name, uidvalidity, uid, rfc_message_id,
            from_name, from_address, subject, snippet,
            received_at, received_at_ms, size_bytes, is_unread, is_starred,
            has_attachments, body_state, created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, 'inbox', 'INBOX', 100, NULL, 'detached-keep@example.com',
            'A', 'a@example.com', 'Det', '', '2026-12-01T00:00:00Z', 1000, 32,
            0, 0, 0, 'Cached', 1000, 1000
         )",
        rusqlite::params![detached_mid.as_str(), h.acct_id.as_str(), move_tid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_ops (account_id, message_id, source_remote_folder, expected_uidvalidity, \
            source_uid, rfc_message_id, op_type, payload, created_at_ms) \
         VALUES (?1, ?2, 'INBOX', NULL, NULL, 'keep-pending@example.com', 'set_read', 'true', 1000)",
        rusqlite::params![h.acct_id.as_str(), keep_mid],
    )
    .unwrap();
    drop(conn);

    h.paths
        .write_blob_atomic(
            &h.acct_id,
            &MessageId::parse(&vanish_mid).unwrap(),
            "blob-vanish",
            b"png",
        )
        .expect("write vanish blob");

    // Remotely move UID 10 from INBOX -> Archive (UID 50), delete UID 12, and delete UID 11 (protected by pending_op)
    // while keeping UID 13 live so Guard 2 still sees `selected.exists > 0`.
    {
        let mut g = h.imap.state.lock().unwrap();
        let inbox = g.folders.get_mut("INBOX").unwrap();
        let moved = inbox
            .messages
            .iter()
            .position(|m| m.uid == 10)
            .map(|idx| inbox.messages.remove(idx))
            .unwrap();
        inbox.messages.retain(|m| m.uid != 11 && m.uid != 12);
        inbox
            .messages
            .push(mock_msg(13, Some("still-live@example.com"), "Live", false));
        let mut arch_copy = moved;
        arch_copy.uid = 50;
        g.folders
            .get_mut("Archive")
            .unwrap()
            .messages
            .push(arch_copy);
        // Guard 1 (BH-11/ECH-10/ECH-15): Archive select fails -> Step 4e MUST NOT prune INBOX.
        g.fail_select_folders.insert(String::from("Archive"));
    }
    let _ = h.sync_once().await;
    assert_eq!(
        rows_for(&h.db(), "move-me@example.com").len(),
        1,
        "any_folder_skipped must suppress Step 4e pruning on INBOX"
    );
    assert_eq!(rows_for(&h.db(), "vanish-me@example.com").len(), 1);

    // Guard 2a (destination folder Archive hits `all_uids.is_empty() && selected.exists > 0`
    // BEFORE Archive has ever ingested UID 50): must set `any_folder_skipped = true` so Step 4e
    // does NOT prune INBOX UID 10 or orphan `local_drafts.thread_id`.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.fail_select_folders.clear();
        g.empty_search_all_folders.insert(String::from("Archive"));
    }
    let _ = h.sync_once().await;
    assert_eq!(
        rows_for(&h.db(), "move-me@example.com").len(),
        1,
        "Guard 2 on destination folder Archive must suppress Step 4e pruning on INBOX"
    );
    assert_eq!(
        rows_for(&h.db(), "vanish-me@example.com").len(),
        1,
        "Guard 2 on Archive suppresses all Step 4e pruning for that cycle"
    );

    // Guard 2b (`all_uids.is_empty() && selected.exists > 0` on INBOX): empty SEARCH ALL on non-empty INBOX must NOT prune.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.empty_search_all_folders.clear();
        g.empty_search_all_folders.insert(String::from("INBOX"));
    }
    let _ = h.sync_once().await;
    assert_eq!(
        rows_for(&h.db(), "vanish-me@example.com").len(),
        1,
        "empty uid_search_all with exists > 0 must not prune INBOX"
    );

    // Clear guard and sync cleanly: Archive UID 50 already ingested, post-loop prunes INBOX UID 10 & UID 12.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.empty_search_all_folders.clear();
    }
    let (_, saw_update) = h.sync_once().await;
    assert!(saw_update, "vanish prune must emit MailboxUpdated");

    let conn = h.db();
    let move_rows = rows_for(&conn, "move-me@example.com");
    assert_eq!(move_rows.len(), 1);
    assert_ne!(move_rows[0].0, move_mid, "old INBOX row pruned");
    assert_eq!(move_rows[0].1.as_deref(), Some("Archive"));
    assert_eq!(move_rows[0].3, Some(50));
    let draft_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM local_drafts WHERE draft_id = ?1",
            rusqlite::params![draft_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        draft_tid.as_deref(),
        Some(move_tid.as_str()),
        "remote INBOX -> Archive move preserves thread_id and local_drafts"
    );
    assert!(
        rows_for(&conn, "vanish-me@example.com").is_empty(),
        "vanished UID 12 pruned"
    );
    assert!(
        !h.paths
            .blobs_dir()
            .join(h.acct_id.as_str())
            .join(&vanish_mid)
            .exists(),
        "vanished message blob dir purged"
    );
    assert_eq!(
        rows_for(&conn, "keep-pending@example.com").len(),
        1,
        "row with pending_op protected from pruning"
    );
    assert_eq!(
        rows_for(&conn, "detached-keep@example.com").len(),
        1,
        "uid IS NULL row protected from pruning"
    );

    // VG-5: Truly empty folder (`all_uids.is_empty() && selected.exists == 0`) prunes last row and emits MailboxUpdated.
    conn.execute("DELETE FROM pending_ops", []).unwrap();
    drop(conn);
    {
        let mut g = h.imap.state.lock().unwrap();
        g.folders.get_mut("INBOX").unwrap().messages.clear();
    }
    let (_, saw_empty_update) = h.sync_once().await;
    assert!(
        saw_empty_update,
        "vanish-only sync cycle emptying a folder must emit MailboxUpdated"
    );
    assert!(
        rows_for(&h.db(), "keep-pending@example.com").is_empty(),
        "last remaining bound row pruned when remote folder truly becomes empty (exists == 0)"
    );

    h.finish().await;
}

#[tokio::test]
async fn uidvalidity_reset_with_remote_move_preserves_thread_and_drafts_and_honors_step_4e_guards()
{
    use super::replay::{Harness, INBOX_UV, fast_timing, mock_msg, mock_state, rows_for};
    use crate::domain::DraftId;

    let state = mock_state(
        vec![
            mock_msg(10, Some("reset-move@example.com"), "ResetMove", false),
            mock_msg(11, Some("reset-stay@example.com"), "ResetStay", false),
        ],
        true,
    );
    let mut h = Harness::boot(
        "uidvalidity-reset-move",
        state,
        fast_timing(Duration::from_millis(30)),
        true,
    )
    .await;

    let conn = h.db();
    let move_tid: String = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE rfc_message_id = 'reset-move@example.com'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let stay_mid = rows_for(&conn, "reset-stay@example.com")[0].0.clone();
    let draft_id = DraftId::new_v7();
    conn.execute(
        "INSERT INTO local_drafts (draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms) \
         VALUES (?1, ?2, ?3, 'QuickReply', '2026-12-01T00:00:00Z', 1000)",
        rusqlite::params![draft_id.as_str(), h.acct_id.as_str(), move_tid],
    )
    .unwrap();
    drop(conn);

    let new_inbox_uv = INBOX_UV + 1;
    let acct_id_str = h.acct_id.as_str().to_owned();
    let inbox_cursor = |conn: &SyncConnection| -> (Option<u32>, Option<u32>) {
        conn.query_row(
            "SELECT uidvalidity, last_synced_uid FROM folder_mappings \
             WHERE account_id = ?1 AND standard_folder = 'inbox'",
            rusqlite::params![acct_id_str.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };

    // Rotate INBOX UIDVALIDITY, keep reset-stay under UID 21, add an rfc_message_id-NULL
    // new-epoch row at UID 22, and move reset-move to Archive UID 50.
    {
        let mut g = h.imap.state.lock().unwrap();
        let inbox = g.folders.get_mut("INBOX").unwrap();
        inbox.uidvalidity = new_inbox_uv;
        inbox.messages = vec![
            mock_msg(21, Some("reset-stay@example.com"), "ResetStay", false),
            mock_msg(22, None, "NoMsgIdNewEpoch", false),
        ];
        g.folders
            .get_mut("Archive")
            .unwrap()
            .messages
            .push(mock_msg(
                50,
                Some("reset-move@example.com"),
                "ResetMove",
                false,
            ));
        // Guard 1: Archive skipped -> defer detached purge AND reset cursor update.
        g.fail_select_folders.insert(String::from("Archive"));
    }
    let count_no_msg_id = |conn: &SyncConnection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE subject = 'NoMsgIdNewEpoch'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let _ = h.sync_once().await;
    {
        let conn = h.db();
        let rows = rows_for(&conn, "reset-move@example.com");
        assert_eq!(rows.len(), 1, "detached INBOX row survives skipped Archive");
        assert_eq!(rows[0].1.as_deref(), Some("INBOX"));
        assert_eq!(rows[0].3, None);
        assert_eq!(
            inbox_cursor(&conn).0,
            Some(INBOX_UV),
            "reset-folder cursor update must defer when Archive is skipped"
        );
        let stay_rows = rows_for(&conn, "reset-stay@example.com");
        assert_eq!(stay_rows[0].2, Some(new_inbox_uv));
        assert_eq!(stay_rows[0].3, Some(21));
        assert_eq!(count_no_msg_id(&conn), 1);
    }

    // Guard 2a: Archive hits `all_uids.is_empty() && selected.exists > 0` -> defer purge & reset cursor,
    // without deleting already-ingested new-epoch `rfc_message_id IS NULL` rows or re-detaching UID 21.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.fail_select_folders.clear();
        g.empty_search_all_folders.insert(String::from("Archive"));
    }
    let _ = h.sync_once().await;
    {
        let conn = h.db();
        assert_eq!(
            rows_for(&conn, "reset-move@example.com").len(),
            1,
            "detached INBOX row survives Guard 2 on Archive"
        );
        assert_eq!(
            inbox_cursor(&conn).0,
            Some(INBOX_UV),
            "reset-folder cursor update must defer under Guard 2 on Archive"
        );
        let stay_rows = rows_for(&conn, "reset-stay@example.com");
        assert_eq!(stay_rows[0].2, Some(new_inbox_uv));
        assert_eq!(stay_rows[0].3, Some(21));
        assert_eq!(
            count_no_msg_id(&conn),
            1,
            "retry cycle must preserve already-ingested new-epoch rfc_message_id IS NULL rows"
        );
    }

    // Guard 2b: INBOX itself hits `all_uids.is_empty() && selected.exists > 0` -> defer purge & reset cursor,
    // without detaching bound INBOX rows or deleting `NoMsgIdNewEpoch`.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.empty_search_all_folders.clear();
        g.empty_search_all_folders.insert(String::from("INBOX"));
    }
    let _ = h.sync_once().await;
    {
        let conn = h.db();
        assert_eq!(
            inbox_cursor(&conn).0,
            Some(INBOX_UV),
            "reset-folder cursor update must defer under Guard 2 on INBOX"
        );
        let stay_rows = rows_for(&conn, "reset-stay@example.com");
        assert_eq!(stay_rows.len(), 1);
        assert_eq!(
            stay_rows[0].3,
            Some(21),
            "Guard 2 on INBOX must not detach already-bound rows"
        );
        assert_eq!(
            count_no_msg_id(&conn),
            1,
            "Guard 2 on INBOX must not delete rfc_message_id IS NULL rows"
        );
    }

    // Clean cycle: Archive joins `move_tid`, Step 4e purges detached INBOX row and updates cursor.
    {
        let mut g = h.imap.state.lock().unwrap();
        g.empty_search_all_folders.clear();
    }
    let _ = h.sync_once().await;
    {
        let conn = h.db();
        let move_rows = rows_for(&conn, "reset-move@example.com");
        assert_eq!(move_rows.len(), 1, "detached INBOX copy purged post-loop");
        assert_eq!(move_rows[0].1.as_deref(), Some("Archive"));
        assert_eq!(move_rows[0].3, Some(50));
        let final_move_tid: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'reset-move@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            final_move_tid, move_tid,
            "moved message must join original thread_id before Step 4e purges detached INBOX row"
        );
        let draft_tid: Option<String> = conn
            .query_row(
                "SELECT thread_id FROM local_drafts WHERE draft_id = ?1",
                rusqlite::params![draft_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            draft_tid.as_deref(),
            Some(move_tid.as_str()),
            "local_drafts.thread_id preserved across UIDVALIDITY reset + remote move"
        );

        let stay_rows = rows_for(&conn, "reset-stay@example.com");
        assert_eq!(stay_rows.len(), 1);
        assert_eq!(stay_rows[0].0, stay_mid, "rebound row keeps message_id");
        assert_eq!(stay_rows[0].2, Some(new_inbox_uv));
        assert_eq!(stay_rows[0].3, Some(21));
        assert_eq!(count_no_msg_id(&conn), 1);

        assert_eq!(
            inbox_cursor(&conn),
            (Some(new_inbox_uv), Some(22)),
            "Step 4e updates reset-folder cursor once all folders succeed"
        );
    }

    // Empty-folder UIDVALIDITY rotation (`exists == 0`): Step 4e clears `last_synced_uid` to None.
    let empty_inbox_uv = new_inbox_uv + 1;
    {
        let mut g = h.imap.state.lock().unwrap();
        let inbox = g.folders.get_mut("INBOX").unwrap();
        inbox.uidvalidity = empty_inbox_uv;
        inbox.messages.clear();
    }
    let _ = h.sync_once().await;
    {
        let conn = h.db();
        assert_eq!(
            inbox_cursor(&conn),
            (Some(empty_inbox_uv), None),
            "Step 4e must clear last_synced_uid on an emptied UIDVALIDITY-reset folder"
        );
        assert!(rows_for(&conn, "reset-stay@example.com").is_empty());
        assert_eq!(count_no_msg_id(&conn), 0);
    }

    h.finish().await;
}
