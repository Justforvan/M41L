//! UI state-machine and rendering tests for Story 3.4 Attachment Rows,
//! safe-open vs save-only executable guards, `rfd` Save flow, `open` launch,
//! and calm inline offline/error notices.

use std::path::PathBuf;
use std::sync::Arc;

use mail_core::domain::{
    AttachmentBlobState, AttachmentId, AttachmentSummary, FetchedBodyDetail, MessageBodyState,
    MessageId, ThreadId,
};

use super::message_view::sample_detail;
use super::{boot_test_core, dummy_account};
use crate::app::message_view::{AttachmentActionError, AttachmentActionState};
use crate::app::{ActiveSurface, AppState, Message};

#[test]
fn story_3_4_attachment_rows_safe_open_vs_save_only_and_offline_notice() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mv-attachments", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let pdf_id = AttachmentId::new_v7();
    let exe_id = AttachmentId::new_v7();
    let bidi_id = AttachmentId::new_v7();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });
    assert_eq!(state.surface, ActiveSurface::MessageView);

    let mut detail = sample_detail(&acct_id, &tid, &mid, MessageBodyState::Cached, false);
    detail.messages[0].has_attachments = true;
    detail.messages[0].attachments = vec![
        AttachmentSummary {
            attachment_id: pdf_id.clone(),
            filename: String::from("report.pdf"),
            mime_type: String::from("application/pdf"),
            size_bytes: 24_576,
            blob_state: AttachmentBlobState::RemoteOnly,
        },
        AttachmentSummary {
            attachment_id: exe_id.clone(),
            filename: String::from("setup.exe"),
            mime_type: String::from("application/octet-stream"),
            size_bytes: 1_572_864,
            blob_state: AttachmentBlobState::RemoteOnly,
        },
        AttachmentSummary {
            attachment_id: bidi_id.clone(),
            filename: String::from("../../evil\u{202E}fdp.exe"),
            mime_type: String::from("application/octet-stream"),
            size_bytes: 4096,
            blob_state: AttachmentBlobState::RemoteOnly,
        },
    ];

    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(detail))));
    // Render flat attachment rows (safe + warning-tinted save-only) without panicking.
    let _ = state.view();

    // 1. UI defense-in-depth rejects `OpenAttachment` on non-allowlisted `.exe` / BiDi spoof.
    let blocked_task = state.update(Message::OpenAttachment {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: exe_id.clone(),
    });
    assert_eq!(blocked_task.units(), 0);
    assert!(!state.message_view.attachment_states.contains_key(&exe_id));

    let blocked_bidi = state.update(Message::OpenAttachment {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: bidi_id.clone(),
    });
    assert_eq!(blocked_bidi.units(), 0);
    assert!(!state.message_view.attachment_states.contains_key(&bidi_id));

    // 2. Safe `.pdf` enters `Busy`, then opens staged path and marks `Cached`.
    let open_task = state.update(Message::OpenAttachment {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: pdf_id.clone(),
    });
    assert!(open_task.units() > 0);
    assert_eq!(
        state.message_view.attachment_states.get(&pdf_id),
        Some(&AttachmentActionState::Busy)
    );

    let att_seq = state.message_view.attachment_seq;
    // Stale seq result is ignored.
    let _ = state.update(Message::AttachmentOpened(
        att_seq.wrapping_sub(1),
        pdf_id.clone(),
        Err(AttachmentActionError::Offline),
    ));
    assert_eq!(
        state.message_view.attachment_states.get(&pdf_id),
        Some(&AttachmentActionState::Busy)
    );

    let staged = PathBuf::from(r"C:\tmp\open\uuid\report.pdf");
    let _ = state.update(Message::AttachmentOpened(
        att_seq,
        pdf_id.clone(),
        Ok(staged.clone()),
    ));
    assert!(!state.message_view.attachment_states.contains_key(&pdf_id));
    assert_eq!(
        state.opened_external_urls,
        vec![staged.to_string_lossy().into_owned()]
    );
    assert_eq!(
        state.message_view.detail.as_ref().expect("detail").messages[0].attachments[0].blob_state,
        AttachmentBlobState::Cached
    );

    // 3. Offline error on `Save` sets calm inline `Offline` state without crashing.
    let save_task = state.update(Message::SaveAttachmentDestinationChosen {
        seq: att_seq,
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: exe_id.clone(),
        destination: Some(root.join("setup.exe")),
    });
    assert!(save_task.units() > 0);
    assert_eq!(
        state.message_view.attachment_states.get(&exe_id),
        Some(&AttachmentActionState::Busy)
    );

    let _ = state.update(Message::AttachmentSaved(
        att_seq,
        exe_id.clone(),
        Err(AttachmentActionError::Offline),
    ));
    assert_eq!(
        state.message_view.attachment_states.get(&exe_id),
        Some(&AttachmentActionState::Offline)
    );
    assert!(state.error_banner.is_none());
    let _ = state.view();

    // 4. Successful `Save` clears offline notice and updates `blob_state` to `Cached`.
    let _ = state.update(Message::AttachmentSaved(att_seq, exe_id.clone(), Ok(())));
    assert!(!state.message_view.attachment_states.contains_key(&exe_id));
    assert_eq!(
        state.message_view.detail.as_ref().expect("detail").messages[0].attachments[1].blob_state,
        AttachmentBlobState::Cached
    );

    // 5. `SaveAttachmentRequested` marks `Busy` while dialog is open; cancelling (`destination: None`) clears `Busy`.
    let req_task = state.update(Message::SaveAttachmentRequested {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: exe_id.clone(),
        sanitized_name: String::from("setup.exe"),
    });
    assert!(req_task.units() > 0);
    assert_eq!(
        state.message_view.attachment_states.get(&exe_id),
        Some(&AttachmentActionState::Busy)
    );
    // Overlapping Save request while dialog is open is ignored.
    let dup_req = state.update(Message::SaveAttachmentRequested {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: exe_id.clone(),
        sanitized_name: String::from("setup.exe"),
    });
    assert_eq!(dup_req.units(), 0);
    let cancel_task = state.update(Message::SaveAttachmentDestinationChosen {
        seq: att_seq,
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: exe_id.clone(),
        destination: None,
    });
    assert_eq!(cancel_task.units(), 0);
    assert!(!state.message_view.attachment_states.contains_key(&exe_id));

    // 6. `BodyFetched` populates `msg.attachments` in `MessageViewState`.
    let fetched_att_id = AttachmentId::new_v7();
    let body_seq = state.message_view.body_fetch_seq;
    let _ = state.update(Message::BodyFetched(
        body_seq,
        mid.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Updated body"),
            raw_plain: Some(String::from("Updated body")),
            raw_html: None,
            snippet: String::from("Updated body"),
            has_attachments: true,
            attachments: vec![AttachmentSummary {
                attachment_id: fetched_att_id.clone(),
                filename: String::from("invoice.pdf"),
                mime_type: String::from("application/pdf"),
                size_bytes: 1024,
                blob_state: AttachmentBlobState::RemoteOnly,
            }],
        }),
    ));
    let updated_atts = &state.message_view.detail.as_ref().expect("detail").messages[0].attachments;
    assert_eq!(updated_atts.len(), 1);
    assert_eq!(updated_atts[0].attachment_id, fetched_att_id);
    assert_eq!(updated_atts[0].filename, "invoice.pdf");

    // 7. OS default-handler launch failure (`fail_next_local_open = true`) and generic `Other`
    //    errors surface `AttachmentActionState::Failed` inline.
    state.fail_next_local_open = true;
    let _ = state.update(Message::AttachmentOpened(
        att_seq,
        pdf_id.clone(),
        Ok(root.join("report.pdf")),
    ));
    assert!(matches!(
        state.message_view.attachment_states.get(&pdf_id),
        Some(AttachmentActionState::Failed(msg)) if !msg.is_empty()
    ));
    let _ = state.view();

    let _ = state.update(Message::AttachmentOpened(
        att_seq,
        pdf_id.clone(),
        Err(AttachmentActionError::Other(String::from("Open failed"))),
    ));
    assert_eq!(
        state.message_view.attachment_states.get(&pdf_id),
        Some(&AttachmentActionState::Failed(String::from("Open failed")))
    );
    let _ = state.view();

    let _ = state.update(Message::AttachmentSaved(
        att_seq,
        exe_id.clone(),
        Err(AttachmentActionError::Other(String::from("Disk full"))),
    ));
    assert_eq!(
        state.message_view.attachment_states.get(&exe_id),
        Some(&AttachmentActionState::Failed(String::from("Disk full")))
    );
    let _ = state.view();

    // 8. Leaving MessageView clears per-attachment state.
    let _ = state.update(Message::AttachmentOpened(
        att_seq,
        pdf_id.clone(),
        Err(AttachmentActionError::Offline),
    ));
    assert!(state.message_view.attachment_states.contains_key(&pdf_id));
    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.attachment_states.is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn message_view_preserves_remote_images_and_attachment_state_across_mailbox_updated_and_thread_merged()
 {
    use mail_core::service::{CoreEvent, RefreshSignal};
    use std::collections::HashMap;

    use crate::app::message_view::prepare_html_session_blocking;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("mv-cross-story-events", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    let tid = ThreadId::new_v7();
    let surviving_tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let busy_att_id = AttachmentId::new_v7();
    let offline_att_id = AttachmentId::new_v7();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });

    let html_body = r#"<p>Report</p><img src="https://cdn.example/chart.png" alt="Chart">"#;
    let mut detail = sample_detail(&acct_id, &tid, &mid, MessageBodyState::Cached, false);
    detail.messages[0].raw_html = Some(html_body.to_owned());
    detail.messages[0].has_attachments = true;
    detail.messages[0].attachments = vec![
        AttachmentSummary {
            attachment_id: busy_att_id.clone(),
            filename: String::from("report.pdf"),
            mime_type: String::from("application/pdf"),
            size_bytes: 2048,
            blob_state: AttachmentBlobState::RemoteOnly,
        },
        AttachmentSummary {
            attachment_id: offline_att_id.clone(),
            filename: String::from("archive.zip"),
            mime_type: String::from("application/zip"),
            size_bytes: 4096,
            blob_state: AttachmentBlobState::RemoteOnly,
        },
    ];

    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(detail))));

    let session = prepare_html_session_blocking(
        html_body.to_owned(),
        Some(String::from("Report")),
        HashMap::new(),
    )
    .expect("session prepared");
    let html_seq = state.message_view.html_seq;
    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid.clone(),
        Ok(session),
    ));

    // Activate opt-in remote images and set one attachment Busy + one attachment Offline.
    let _ = state.update(Message::LoadRemoteImages(mid.clone()));
    let remote_seq = state.message_view.remote_images_seq;
    let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let _ = state.update(Message::RemoteImagesLoaded(
        remote_seq,
        mid.clone(),
        Ok(HashMap::from([(
            String::from("https://cdn.example/chart.png"),
            png,
        )])),
    ));
    let _ = state.update(Message::OpenAttachment {
        account_id: acct_id.clone(),
        message_id: mid.clone(),
        attachment_id: busy_att_id.clone(),
    });
    let att_seq = state.message_view.attachment_seq;
    let _ = state.update(Message::AttachmentSaved(
        att_seq,
        offline_att_id.clone(),
        Err(AttachmentActionError::Offline),
    ));

    assert!(state.message_view.allow_remote_images.contains(&mid));
    assert_eq!(
        state.message_view.attachment_states.get(&busy_att_id),
        Some(&AttachmentActionState::Busy)
    );
    assert_eq!(
        state.message_view.attachment_states.get(&offline_att_id),
        Some(&AttachmentActionState::Offline)
    );

    // 1. `RefreshSignal::MailboxUpdated` spawns reload tasks while preserving MessageView state.
    let refresh_task = state.update(Message::CoreRefresh(RefreshSignal::MailboxUpdated(
        acct_id.clone(),
    )));
    assert!(refresh_task.units() > 0);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&tid));
    assert!(state.message_view.allow_remote_images.contains(&mid));
    assert_eq!(
        state.message_view.attachment_states.get(&busy_att_id),
        Some(&AttachmentActionState::Busy)
    );
    assert_eq!(
        state.message_view.attachment_states.get(&offline_att_id),
        Some(&AttachmentActionState::Offline)
    );
    let _ = state.view();

    // 2. `CoreEvent::ThreadMerged` retargets `thread_id` to `surviving_thread_id` while
    //    preserving `allow_remote_images` and `attachment_states` cleanly.
    let merge_task = state.update(Message::CoreControl(CoreEvent::ThreadMerged {
        account_id: acct_id.clone(),
        surviving_thread_id: surviving_tid.clone(),
        merged_thread_ids: vec![tid.clone()],
    }));
    assert!(merge_task.units() > 0);
    assert_eq!(state.surface, ActiveSurface::MessageView);
    assert_eq!(state.message_view.thread_id.as_ref(), Some(&surviving_tid));
    assert!(state.message_view.allow_remote_images.contains(&mid));
    assert_eq!(
        state.message_view.attachment_states.get(&busy_att_id),
        Some(&AttachmentActionState::Busy)
    );
    assert_eq!(
        state.message_view.attachment_states.get(&offline_att_id),
        Some(&AttachmentActionState::Offline)
    );
    let _ = state.view();

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
