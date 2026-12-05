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
