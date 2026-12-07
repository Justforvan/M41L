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
    AttachmentBlobState, DraftId, DraftListQuery, DraftPrefill, MailboxScope, StandardFolder,
    SyncInterval, ThreadListQuery,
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

    // 3b. UIDVALIDITY rollover rejects on-demand download without writing blob or destination.
    imap.state.lock().expect("lock").fail_next_opens = 0;
    {
        let mut st = imap.state.lock().expect("lock");
        st.folders.get_mut("INBOX").expect("INBOX").uidvalidity = 999;
    }
    let uv_err = core
        .save_attachment(
            &account.account_id,
            &msg.message_id,
            &exe_att.attachment_id,
            save_dest.clone(),
        )
        .await
        .expect_err("UIDVALIDITY rollover must return AttachmentUnavailableOffline");
    assert_eq!(uv_err, CoreError::AttachmentUnavailableOffline);
    assert!(!save_dest.exists());
    let exe_blob_path = paths.blob_path(
        &account.account_id,
        &msg.message_id,
        exe_att.attachment_id.as_str(),
    );
    assert!(
        !exe_blob_path.exists(),
        "UIDVALIDITY mismatch must not write blob file"
    );
    let after_uv_detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("reload detail after uv mismatch")
        .expect("detail");
    let exe_after_uv = after_uv_detail.messages[0]
        .attachments
        .iter()
        .find(|a| a.attachment_id == exe_att.attachment_id)
        .expect("exe att");
    assert_eq!(exe_after_uv.blob_state, AttachmentBlobState::RemoteOnly);

    // 3c. Remote-expunged UID also returns AttachmentUnavailableOffline without writing blob.
    let saved_msg = {
        let mut st = imap.state.lock().expect("lock");
        let inbox = st.folders.get_mut("INBOX").expect("INBOX");
        inbox.uidvalidity = 42;
        let pos = inbox
            .messages
            .iter()
            .position(|m| m.uid == 101)
            .expect("uid 101");
        inbox.messages.remove(pos)
    };
    let expunged_err = core
        .save_attachment(
            &account.account_id,
            &msg.message_id,
            &exe_att.attachment_id,
            save_dest.clone(),
        )
        .await
        .expect_err("expunged UID must return AttachmentUnavailableOffline");
    assert_eq!(expunged_err, CoreError::AttachmentUnavailableOffline);
    assert!(!exe_blob_path.exists());

    // Restore UID 101 for step 4.
    {
        let mut st = imap.state.lock().expect("lock");
        st.folders
            .get_mut("INBOX")
            .expect("INBOX")
            .messages
            .push(saved_msg);
    }

    // 4. Go back online: `save_attachment` downloads `.exe`, caches blob, and writes file + MotW.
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

#[tokio::test]
async fn old_headers_only_html_fetch_body_loads_inline_cid_and_opens_remote_pdf() {
    let (root, paths) = temp_paths("cross-story-fetch-body-cid-and-pdf");
    let now_ms = Timestamp::now().as_millisecond();
    // > 90 days old so initial sync stores it as `HeadersOnly`.
    let old_ms = now_ms - 120 * 24 * 60 * 60 * 1_000;

    // Valid 1x1 PNG (68 bytes) encoded as standard base64.
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 128, 255, 255]));
    let mut png_buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut png_buf, image::ImageFormat::Png)
        .expect("encode 1x1 png");
    let expected_png = png_buf.into_inner();
    let png_b64 = encode_base64_test(&expected_png);

    let header_bytes = concat!(
        "From: Reports <reports@example.com>\r\n",
        "To: Alice <alice@example.com>\r\n",
        "Subject: Archived HTML report\r\n",
        "Message-ID: <old-html-cid-pdf@example.com>\r\n",
        "Date: Thu, 06 Aug 2026 10:00:00 +0000\r\n",
        "\r\n"
    )
    .as_bytes()
    .to_vec();

    let rfc822_bytes = format!(
        concat!(
            "From: Reports <reports@example.com>\r\n",
            "To: Alice <alice@example.com>\r\n",
            "Subject: Archived HTML report\r\n",
            "Message-ID: <old-html-cid-pdf@example.com>\r\n",
            "Date: Thu, 06 Aug 2026 10:00:00 +0000\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix-outer\"\r\n",
            "\r\n",
            "--mix-outer\r\n",
            "Content-Type: multipart/related; boundary=\"rel-inner\"\r\n",
            "\r\n",
            "--rel-inner\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Archived report</p><img src=\"cid:logo@example.com\" alt=\"Logo\">\r\n",
            "--rel-inner\r\n",
            "Content-Type: image/png; name=\"logo.png\"\r\n",
            "Content-ID: <logo@example.com>\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "{png_b64}\r\n",
            "--rel-inner--\r\n",
            "--mix-outer\r\n",
            "Content-Type: application/pdf; name=\"annual.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"annual.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "aGVsbG8gcGRmIQ==\r\n",
            "--mix-outer--\r\n"
        ),
        png_b64 = png_b64
    )
    .into_bytes();

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 77,
            special_use: None,
            messages: vec![MockMessage {
                uid: 201,
                internal_date_ms: old_ms,
                size_bytes: rfc822_bytes.len() as u64,
                is_unread: true,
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
    let thread_id = thread_id.expect("synced old thread");

    // 1. Initial sync stored the >90-day message as `HeadersOnly`.
    let initial_detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("load detail")
        .expect("detail");
    let msg = &initial_detail.messages[0];
    assert_eq!(msg.body_state, crate::domain::MessageBodyState::HeadersOnly);
    assert!(msg.attachments.is_empty());

    // 2. On-demand `fetch_body` caches the HTML body + inline CID blob and records only the
    //    non-inline PDF as `RemoteOnly` in `attachments`.
    let fetched = core
        .fetch_body(&account.account_id, &msg.message_id)
        .await
        .expect("fetch_body succeeds");
    assert_eq!(fetched.body_state, crate::domain::MessageBodyState::Cached);
    assert!(
        fetched
            .raw_html
            .as_deref()
            .is_some_and(|h| h.contains("cid:logo@example.com"))
    );
    assert_eq!(fetched.attachments.len(), 1);
    let pdf_att = &fetched.attachments[0];
    assert_eq!(pdf_att.filename, "annual.pdf");
    assert_eq!(pdf_att.blob_state, AttachmentBlobState::RemoteOnly);

    // 3. `load_inline_cid_blobs` loads the validated inline 1x1 PNG from local blobs/.
    let cid_blobs = core
        .load_inline_cid_blobs(&account.account_id, &msg.message_id)
        .await
        .expect("load_inline_cid_blobs succeeds");
    assert_eq!(cid_blobs.get("logo@example.com"), Some(&expected_png));

    // 4. `open_attachment` downloads, caches, and stages `annual.pdf` with MotW `:Zone.Identifier`,
    //    leaving the inline CID excluded from non-inline `attachments`.
    let staged_pdf = core
        .open_attachment(&account.account_id, &msg.message_id, &pdf_att.attachment_id)
        .await
        .expect("open_attachment succeeds");
    assert_eq!(
        std::fs::read(&staged_pdf).expect("read staged pdf"),
        b"hello pdf!"
    );
    let mut ads = staged_pdf.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(ads)).expect("read MotW"),
        "[ZoneTransfer]\r\nZoneId=3\r\n"
    );
    assert!(
        paths
            .blob_path(
                &account.account_id,
                &msg.message_id,
                pdf_att.attachment_id.as_str()
            )
            .exists()
    );

    let final_detail = core
        .load_thread_detail(&thread_id, StandardFolder::Inbox)
        .await
        .expect("reload detail")
        .expect("detail");
    assert_eq!(final_detail.messages[0].attachments.len(), 1);
    assert_eq!(
        final_detail.messages[0].attachments[0].filename,
        "annual.pdf"
    );
    assert_eq!(
        final_detail.messages[0].attachments[0].blob_state,
        AttachmentBlobState::Cached
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

fn encode_base64_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[tokio::test]
async fn forward_draft_copies_remote_only_attachment_through_priority_slot() {
    let (root, paths) = temp_paths("forward-remote-draft");
    let now_ms = Timestamp::now().as_millisecond();
    let rfc822_bytes = concat!(
        "From: Sender <sender@example.com>\r\n",
        "To: Alice <alice@example.com>\r\n",
        "Subject: Forward this report\r\n",
        "Message-ID: <forward-remote@example.com>\r\n",
        "Date: Mon, 01 Dec 2026 10:00:00 +0000\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"fwd1\"\r\n",
        "\r\n",
        "--fwd1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Forwarded source body.\r\n",
        "--fwd1\r\n",
        "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"report.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "aGVsbG8gcGRmIQ==\r\n",
        "--fwd1--\r\n"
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
                uid: 301,
                internal_date_ms: now_ms,
                size_bytes: rfc822_bytes.len() as u64,
                is_unread: false,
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
        .expect("load detail")
        .expect("detail");
    let message = &detail.messages[0];
    let attachment = message
        .attachments
        .iter()
        .find(|attachment| attachment.filename == "report.pdf")
        .expect("remote pdf attachment");
    assert_eq!(attachment.blob_state, AttachmentBlobState::RemoteOnly);
    assert!(
        !paths
            .blob_path(
                &account.account_id,
                &message.message_id,
                attachment.attachment_id.as_str(),
            )
            .exists()
    );

    let draft_id = DraftId::new_v7();
    let draft = core
        .create_draft(
            draft_id.clone(),
            Some(account.account_id.clone()),
            DraftPrefill::Forward {
                thread_id: thread_id.clone(),
                source_message_id: Some(message.message_id.clone()),
            },
        )
        .await
        .expect("forward remote attachment");
    assert_eq!(draft.attachments.len(), 1);
    assert!(draft.attachments[0].blob_available);
    assert_eq!(draft.attachments[0].filename, "report.pdf");
    assert!(paths.draft_blob_exists(
        &account.account_id,
        &draft_id,
        &draft.attachments[0].attachment_id,
    ));
    assert_eq!(
        paths
            .read_draft_blob_verified(
                &account.account_id,
                &draft_id,
                &draft.attachments[0].attachment_id,
            )
            .expect("read draft blob")
            .expect("draft blob present"),
        b"hello pdf!"
    );
    let page = core
        .list_drafts(DraftListQuery {
            scope: MailboxScope::Account(account.account_id.clone()),
            offset: 0,
            limit: 10,
        })
        .await
        .expect("list drafts");
    assert_eq!(page.total_count, 1);
    assert_eq!(page.rows[0].draft_id, draft_id);

    core.discard_draft(&draft_id).await.expect("discard");
    assert!(
        !paths
            .draft_blob_dir(&account.account_id, &draft_id)
            .exists()
    );
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
