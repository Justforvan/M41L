//! Integration tests for Story 3.4 on-demand `RemoteOnly -> Cached` attachment downloads,
//! priority-slot execution, Copy-Commit-Sweep persistence, safe-open allowlist enforcement,
//! fail-closed MotW staging, and best-effort MotW saving.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;

use super::{
    MockFolder, MockImapBackend, MockImapState, MockMessage, OkSmtpBackend, sample_add_request,
    temp_paths,
};
use crate::credentials::InMemoryCredentialStore;
use crate::domain::{
    AttachmentBlobState, MailboxScope, StandardFolder, SyncInterval, ThreadListQuery,
};
use crate::error::CoreError;
use crate::service::{CoreHandle, NoopAccountRemovalHook};
use crate::sync::worker::SyncTimingConfig;

#[tokio::test]
async fn open_and_save_attachment_on_demand_priority_slot_caches_blob_writes_motw_and_blocks_unsafe()
{
    let (root, paths) = temp_paths("attachments-on-demand");
    let now_ms = Timestamp::now().as_millisecond();

    // Base64("PDF-REPORT-BYTES") = "UERG\\-..." -> use clean base64:
    // "PDF-REPORT-BYTES" -> "UERGLL..." actually let's use simple known ASCII base64:
    // "hello pdf!" -> "aGVsbG8gcGRmIQ=="
    // "MZ-unsafe-exe" -> "TVotdW5zYWZlLWV4ZQ=="
    let rfc822_bytes = concat!(
        "From: Sender <sender@example.com>\r\n",
        "To: Alice <alice@example.com>\r\n",
        "Subject: Quarterly report and installer\r\n",
        "Message-ID: <att-msg-1@example.com>\r\n",
        "Date: Mon, 01 Dec 2026 10:00:00 +0000\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix1\"\r\n",
        "\r\n",
        "--mix1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "See attached files.\r\n",
        "--mix1\r\n",
        "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"report.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "aGVsbG8gcGRmIQ==\r\n",
        "--mix1\r\n",
        "Content-Type: application/octet-stream; name=\"setup.exe\"\r\n",
        "Content-Disposition: attachment; filename=\"setup.exe\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "TVotdW5zYWZlLWV4ZQ==\r\n",
        "--mix1--\r\n"
    )
    .as_bytes()
    .to_vec();

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 42,
            special_use: None,
            messages: vec![MockMessage {
                uid: 101,
                internal_date_ms: now_ms,
                size_bytes: rfc822_bytes.len() as u64,
                is_unread: true,
                is_starred: false,
                bodystructure: String::new(),
                header_bytes: rfc822_bytes.clone(),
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
        .expect("boot core"),
    );

    let account = core
        .add_account(sample_add_request())
        .await
        .expect("add account");
    let _ = core
        .update_account_preferences(
            &account.account_id,
            crate::domain::AccountPreferenceUpdate::SetSyncInterval {
                sync_interval: SyncInterval::Manual,
            },
        )
        .await
        .expect("set manual");
    core.manual_sync(Some(account.account_id.clone()))
        .await
        .expect("initial manual sync");

    // Wait for initial sync to ingest the message.
    let mut thread_id = None;
    for _ in 0..40 {
        let page = core
            .list_threads_page(ThreadListQuery {
                scope: MailboxScope::Account(account.account_id.clone()),
                folder: StandardFolder::Inbox,
                limit: 10,
                offset: 0,
                unread_only: false,
                starred_only: false,
                search_query: None,
            })
            .await
            .expect("list threads");
        if let Some(row) = page.rows.first() {
            thread_id = Some(row.thread_id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let thread_id = thread_id.expect("synced thread");

    let detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("load thread detail")
        .expect("thread detail present");
    assert_eq!(detail.messages.len(), 1);
    let msg = &detail.messages[0];
    assert_eq!(msg.attachments.len(), 2);

    let pdf_att = msg
        .attachments
        .iter()
        .find(|a| a.filename == "report.pdf")
        .expect("pdf attachment");
    let exe_att = msg
        .attachments
        .iter()
        .find(|a| a.filename == "setup.exe")
        .expect("exe attachment");
    assert_eq!(pdf_att.blob_state, AttachmentBlobState::RemoteOnly);
    assert_eq!(exe_att.blob_state, AttachmentBlobState::RemoteOnly);

    // 1. Non-allowlisted `.exe` MUST be rejected by `open_attachment` with `AttachmentOpenBlocked`.
    let blocked = core
        .open_attachment(&account.account_id, &msg.message_id, &exe_att.attachment_id)
        .await
        .expect_err("open_attachment must reject .exe");
    assert_eq!(blocked, CoreError::AttachmentOpenBlocked);
    assert!(
        !paths
            .blob_path(
                &account.account_id,
                &msg.message_id,
                exe_att.attachment_id.as_str()
            )
            .exists(),
        "blocked open_attachment must not download or cache blob"
    );

    // 2. Safe `.pdf` downloads on demand via priority slot (blocked while priority slot is held),
    //    caches blob, and stages MotW file.
    let opens_before = imap.state.lock().expect("lock").session_opens;
    let held_permit = core
        .sync_supervisor()
        .acquire_priority_slot(&account.account_id)
        .await
        .expect("acquire priority slot");
    let core_for_open = Arc::clone(&core);
    let acct_for_open = account.account_id.clone();
    let msg_for_open = msg.message_id.clone();
    let att_for_open = pdf_att.attachment_id.clone();
    let open_handle = tokio::spawn(async move {
        core_for_open
            .open_attachment(&acct_for_open, &msg_for_open, &att_for_open)
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!open_handle.is_finished());
    assert_eq!(
        imap.state.lock().expect("lock").session_opens,
        opens_before,
        "open_attachment must wait for the 1-permit priority slot before opening IMAP"
    );
    drop(held_permit);
    let staged_pdf = open_handle
        .await
        .expect("open_attachment task join")
        .expect("open safe pdf");
    assert_eq!(
        std::fs::read(&staged_pdf).expect("read staged pdf"),
        b"hello pdf!"
    );
    let mut ads = staged_pdf.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(ads)).expect("read staged pdf MotW"),
        "[ZoneTransfer]\r\nZoneId=3\r\n"
    );
    let cached_blob_path = paths.blob_path(
        &account.account_id,
        &msg.message_id,
        pdf_att.attachment_id.as_str(),
    );
    assert!(cached_blob_path.exists(), "blob must persist under blobs/");
    assert_eq!(
        std::fs::read(&cached_blob_path).expect("read cached blob"),
        b"hello pdf!"
    );

    // Thread detail now reports `report.pdf` as `Cached`.
    let updated_detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("reload detail")
        .expect("detail");
    let updated_pdf = updated_detail.messages[0]
        .attachments
        .iter()
        .find(|a| a.attachment_id == pdf_att.attachment_id)
        .expect("updated pdf");
    assert_eq!(updated_pdf.blob_state, AttachmentBlobState::Cached);

    // 3. Go offline: cached `.pdf` still opens from local blob with ZERO network,
    //    while `RemoteOnly` `.exe` returns `AttachmentUnavailableOffline`.
    imap.state.lock().expect("lock").fail_next_opens = 1;

    let offline_open_pdf = core
        .open_attachment(&account.account_id, &msg.message_id, &pdf_att.attachment_id)
        .await
        .expect("cached pdf must open offline with zero network");
    assert_eq!(
        std::fs::read(&offline_open_pdf).expect("read offline staged pdf"),
        b"hello pdf!"
    );

    let save_dest = root.join("saved-setup.exe");
    let offline_err = core
        .save_attachment(
            &account.account_id,
            &msg.message_id,
            &exe_att.attachment_id,
            save_dest.clone(),
        )
        .await
        .expect_err("offline RemoteOnly save must return AttachmentUnavailableOffline");
    assert_eq!(offline_err, CoreError::AttachmentUnavailableOffline);
    assert!(!save_dest.exists());

    // 4. Go back online: `save_attachment` downloads `.exe`, caches blob, and writes file + MotW.
    imap.state.lock().expect("lock").fail_next_opens = 0;
    core.save_attachment(
        &account.account_id,
        &msg.message_id,
        &exe_att.attachment_id,
        save_dest.clone(),
    )
    .await
    .expect("save .exe online");
    assert_eq!(
        std::fs::read(&save_dest).expect("read saved exe"),
        b"MZ-unsafe-exe"
    );
    let mut exe_ads = save_dest.as_os_str().to_os_string();
    exe_ads.push(":Zone.Identifier");
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(exe_ads)).expect("read saved exe MotW"),
        "[ZoneTransfer]\r\nZoneId=3\r\n"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
