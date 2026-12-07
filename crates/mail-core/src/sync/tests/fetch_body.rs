//! Integration tests for Story 3.1 `CoreHandle::fetch_body` priority-slot on-demand loading,
//! Copy-Commit-Sweep inline blobs, FTS5 indexing, and `CoreError::BodyUnavailableOffline`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;

use super::{
    MockFolder, MockImapBackend, MockImapState, MockMessage, OkSmtpBackend, sample_add_request,
    temp_paths,
};
use crate::credentials::InMemoryCredentialStore;
use crate::domain::{
    MailboxScope, MessageBodyState, StandardFolder, SyncInterval, ThreadListQuery,
};
use crate::error::CoreError;
use crate::service::{CoreHandle, NoopAccountRemovalHook, RefreshSignal};
use crate::sync::ingest::SYNC_WINDOW_MS;
use crate::sync::worker::SyncTimingConfig;

#[tokio::test]
async fn fetch_body_uses_priority_slot_caches_90d_message_and_indexes_fts() {
    let (root, paths) = temp_paths("fetch-body-online");
    let now_ms = Timestamp::now().as_millisecond();
    let old_ms = now_ms - SYNC_WINDOW_MS - (10 * 24 * 60 * 60 * 1000);

    let header_bytes = b"From: Archive <archive@example.com>\r\n\
To: Alice <alice@example.com>\r\n\
Subject: Legacy contract\r\n\
Message-ID: <old-90d@example.com>\r\n\
Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n"
        .to_vec();

    let rfc822_bytes = concat!(
        "From: Archive <archive@example.com>\r\n",
        "To: Alice <alice@example.com>\r\n",
        "Subject: Legacy contract\r\n",
        "Message-ID: <old-90d@example.com>\r\n",
        "Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/related; boundary=\"b1\"\r\n",
        "\r\n",
        "--b1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "On-demand body with uniquefetchtoken90d.\r\n",
        "--b1\r\n",
        "Content-Type: image/png\r\n",
        "Content-ID: <logo@example.com>\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--b1\r\n",
        "Content-Type: application/pdf; name=\"contract.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"contract.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "aGVsbG8gcGRmIQ==\r\n",
        "--b1--\r\n"
    )
    .as_bytes()
    .to_vec();

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 77,
            special_use: None,
            messages: vec![MockMessage {
                uid: 901,
                internal_date_ms: old_ms,
                size_bytes: rfc822_bytes.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::new(),
                header_bytes,
                rfc822_bytes,
            }],
        },
    );

    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: false,
        ..MockImapState::default()
    }));
    let creds = Arc::new(InMemoryCredentialStore::default());
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        max_idle_cycle: Duration::from_millis(200),
        poll_override: Some(Duration::from_secs(3600)),
    };

    let core = Arc::new(
        CoreHandle::boot_with_ports_hook_and_timing(
            paths.clone(),
            creds,
            Arc::clone(&imap) as Arc<dyn crate::net::ImapBackend>,
            smtp,
            Arc::new(NoopAccountRemovalHook),
            timing,
        )
        .await
        .expect("boot"),
    );

    let mut refresh_rx = core.subscribe_refresh();
    let acct = core.add_account(sample_add_request()).await.expect("add");

    // Wait for initial sync to ingest the >90d message as HeadersOnly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let thread_id = loop {
        let page = core
            .list_threads_page(ThreadListQuery {
                scope: MailboxScope::Account(acct.account_id.clone()),
                folder: StandardFolder::Inbox,
                unread_only: false,
                starred_only: false,
                search_query: None,
                offset: 0,
                limit: 10,
            })
            .await
            .expect("list");
        if let Some(row) = page.rows.first() {
            break row.thread_id.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for sync"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let detail_before = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("detail")
        .expect("exists");
    assert_eq!(detail_before.messages.len(), 1);
    assert_eq!(
        detail_before.messages[0].body_state,
        MessageBodyState::HeadersOnly
    );
    let msg_id = detail_before.messages[0].message_id.clone();

    // Verify priority slot contention: holding the 1-permit priority slot blocks `fetch_body`
    // before opening any IMAP session, and releasing the permit lets it complete.
    let (_, prio_before) = core
        .sync_supervisor()
        .socket_permits_snapshot(&acct.account_id)
        .await
        .expect("worker running");
    assert_eq!(prio_before, 1);

    let opens_before = imap.state.lock().expect("lock").session_opens;
    let held_permit = core
        .sync_supervisor()
        .acquire_priority_slot(&acct.account_id)
        .await
        .expect("acquire priority slot");
    let (_, prio_while_held) = core
        .sync_supervisor()
        .socket_permits_snapshot(&acct.account_id)
        .await
        .expect("worker running");
    assert_eq!(prio_while_held, 0);

    let core_for_fetch = Arc::clone(&core);
    let acct_for_fetch = acct.account_id.clone();
    let msg_for_fetch = msg_id.clone();
    let fetch_handle = tokio::spawn(async move {
        core_for_fetch
            .fetch_body(&acct_for_fetch, &msg_for_fetch)
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!fetch_handle.is_finished());
    assert_eq!(imap.state.lock().expect("lock").session_opens, opens_before);

    drop(held_permit);
    let fetched = fetch_handle
        .await
        .expect("fetch_body task join")
        .expect("fetch_body online");
    assert_eq!(fetched.body_state, MessageBodyState::Cached);
    assert!(fetched.body_plain.contains("uniquefetchtoken90d"));
    assert_eq!(fetched.attachments.len(), 1);
    assert_eq!(fetched.attachments[0].filename, "contract.pdf");

    // Confirm MailboxUpdated signal was emitted.
    let mut saw_mailbox_updated = false;
    while let Ok(sig) = refresh_rx.try_recv() {
        if sig == RefreshSignal::MailboxUpdated(acct.account_id.clone()) {
            saw_mailbox_updated = true;
        }
    }
    assert!(saw_mailbox_updated);

    // Confirm inline blob was written under blobs/<acct>/<msg>/ via Copy-Commit-Sweep.
    let msg_blob_dir = paths
        .blobs_dir()
        .join(acct.account_id.as_str())
        .join(msg_id.as_str());
    let blob_count = std::fs::read_dir(&msg_blob_dir)
        .expect("blob dir exists")
        .count();
    assert_eq!(blob_count, 1);

    // Confirm FTS5 indexed the newly fetched body.
    let fts_page = core
        .list_threads_page(ThreadListQuery {
            scope: MailboxScope::Account(acct.account_id.clone()),
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: Some(String::from("uniquefetchtoken90d")),
            offset: 0,
            limit: 10,
        })
        .await
        .expect("fts");
    assert_eq!(fts_page.total_count, 1);

    // Second fetch_body returns cached body without opening another IMAP session.
    let opens_after_first = imap.state.lock().expect("lock").session_opens;
    assert!(opens_after_first > opens_before);
    let cached_again = core
        .fetch_body(&acct.account_id, &msg_id)
        .await
        .expect("fetch_body cached");
    assert_eq!(cached_again.body_state, MessageBodyState::Cached);
    assert_eq!(cached_again.attachments.len(), 1);
    assert_eq!(cached_again.attachments[0].filename, "contract.pdf");
    assert_eq!(
        imap.state.lock().expect("lock").session_opens,
        opens_after_first
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn fetch_body_offline_returns_body_unavailable_offline_without_corrupting_db() {
    let (root, paths) = temp_paths("fetch-body-offline");
    let now_ms = Timestamp::now().as_millisecond();
    let old_ms = now_ms - SYNC_WINDOW_MS - (15 * 24 * 60 * 60 * 1000);

    let header_bytes = b"From: Archive <archive@example.com>\r\n\
Subject: Offline old mail\r\n\
Message-ID: <offline-old@example.com>\r\n\
Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n"
        .to_vec();

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 88,
            special_use: None,
            messages: vec![MockMessage {
                uid: 902,
                internal_date_ms: old_ms,
                size_bytes: 512,
                is_unread: false,
                is_starred: false,
                bodystructure: String::new(),
                header_bytes,
                rfc822_bytes:
                    b"From: Archive <archive@example.com>\r\nSubject: Offline old mail\r\n\r\nBody"
                        .to_vec(),
            }],
        },
    );

    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: false,
        ..MockImapState::default()
    }));
    let creds = Arc::new(InMemoryCredentialStore::default());
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        max_idle_cycle: Duration::from_millis(200),
        poll_override: Some(Duration::from_secs(3600)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths,
        creds,
        Arc::clone(&imap) as Arc<dyn crate::net::ImapBackend>,
        smtp,
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot");

    let acct = core.add_account(sample_add_request()).await.expect("add");
    // Switch to Manual after initial sync so background worker doesn't consume fail_next_opens.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let thread_id = loop {
        let page = core
            .list_threads_page(ThreadListQuery {
                scope: MailboxScope::Account(acct.account_id.clone()),
                folder: StandardFolder::Inbox,
                unread_only: false,
                starred_only: false,
                search_query: None,
                offset: 0,
                limit: 10,
            })
            .await
            .expect("list");
        if let Some(row) = page.rows.first() {
            break row.thread_id.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for sync"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    core.update_account_preferences(
        &acct.account_id,
        crate::domain::AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Manual,
        },
    )
    .await
    .expect("manual");

    let detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("detail")
        .expect("exists");
    let msg_id = detail.messages[0].message_id.clone();

    // Simulate offline IMAP transport failure.
    imap.state.lock().expect("lock").fail_next_opens = 1;
    let err = core
        .fetch_body(&acct.account_id, &msg_id)
        .await
        .expect_err("expected offline error");
    assert_eq!(err, CoreError::BodyUnavailableOffline);
    assert_eq!(err.to_string(), "Offline · Reconnect to load");

    // DB remains uncorrupted and message stays HeadersOnly.
    let detail_after = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("detail")
        .expect("exists");
    assert_eq!(
        detail_after.messages[0].body_state,
        MessageBodyState::HeadersOnly
    );

    // Simulate UIDVALIDITY mismatch on server -> BodyUnavailableOffline and row stays HeadersOnly.
    imap.state
        .lock()
        .expect("lock")
        .folders
        .get_mut("INBOX")
        .expect("inbox")
        .uidvalidity = 999;
    let uv_err = core
        .fetch_body(&acct.account_id, &msg_id)
        .await
        .expect_err("expected uidvalidity mismatch unavailable");
    assert_eq!(uv_err, CoreError::BodyUnavailableOffline);
    let detail_after_uv = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("detail")
        .expect("exists");
    assert_eq!(
        detail_after_uv.messages[0].body_state,
        MessageBodyState::HeadersOnly
    );
    imap.state
        .lock()
        .expect("lock")
        .folders
        .get_mut("INBOX")
        .expect("inbox")
        .uidvalidity = 88;

    // Simulate remote expunge (UID removed from server) -> BodyUnavailableOffline.
    imap.state
        .lock()
        .expect("lock")
        .folders
        .get_mut("INBOX")
        .expect("inbox")
        .messages
        .clear();
    let expunged_err = core
        .fetch_body(&acct.account_id, &msg_id)
        .await
        .expect_err("expected expunged unavailable");
    assert_eq!(expunged_err, CoreError::BodyUnavailableOffline);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}
