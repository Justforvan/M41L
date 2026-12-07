//! Unit tests for Story 3.2 HTML reading inside `ActiveSurface::MessageView`:
//! sanitized HTML session prep, local raster vs SVG `cid:` filtering, panic containment
//! degradation to `plain_fallback`, and hyperlink validation routing.

use std::collections::HashMap;
use std::sync::Arc;

use mail_core::domain::{
    FetchedBodyDetail, MessageBodyState, MessageId, StandardFolder, ThreadId, ThreadMessageDetail,
    ThreadTriageAction,
};
use mail_render::links::MailtoTarget;

use super::composer::state_with_account;
use super::message_view::sample_detail;
use super::{boot_test_core, drive_output, dummy_account};
use crate::app::message_view::{
    MessageHtmlState, prepare_html_session_blocking, run_with_panic_containment,
};
use crate::app::{ActiveSurface, AppState, Message};

#[test]
fn html_reading_cid_raster_vs_svg_panic_degradation_and_hyperlink_validation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("msg-view-html-3-2", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);
    let tid = ThreadId::new_v7();
    let mid_html = MessageId::new_v7();
    let mid_empty = MessageId::new_v7();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid.clone(),
    });

    let html_body = r#"
        <script>alert('xss')</script>
        <style>body { background: url(https://tracker.example/bg.png); }</style>
        <h1>Welcome</h1>
        <p style="position:fixed; background-image:url(https://tracker.example/p.gif); behavior:url(x.htc)">
            Visit <a href="https://example.com/a">site</a> or
            <a href="mailto:alice@example.com?subject=Hi">email</a>.
        </p>
        <img src="cid:<Logo@Example>" alt="Logo">
        <img src="cid:evil-svg" alt="Blocked SVG">
        <img src="https://cdn.example/remote.png" alt="Remote">
    "#;

    let mut detail = sample_detail(&acct_id, &tid, &mid_html, MessageBodyState::Cached, false);
    detail.messages[0].body_plain = String::from("Plain fallback text");
    detail.messages[0].raw_plain = Some(String::from("Plain fallback text"));
    detail.messages[0].raw_html = Some(html_body.to_owned());
    detail.messages.push(ThreadMessageDetail {
        message_id: mid_empty.clone(),
        account_id: acct_id.clone(),
        standard_folder: StandardFolder::Inbox,
        from_name: String::from("Empty"),
        from_address: String::from("empty@example.test"),
        to_addresses: Vec::new(),
        cc_addresses: Vec::new(),
        subject: String::from("Empty body"),
        snippet: String::new(),
        received_at: String::from("2026-12-05T10:05:00Z"),
        received_at_ms: 2_000,
        is_unread: false,
        is_starred: false,
        has_attachments: false,
        body_state: MessageBodyState::Cached,
        body_plain: String::new(),
        raw_plain: None,
        raw_html: None,
        attachments: Vec::new(),
    });

    let seq = state.message_view.detail_seq;
    let prep_task = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(detail))));
    assert!(prep_task.units() > 0);
    assert!(matches!(
        state.message_view.html_states.get(&mid_html),
        Some(MessageHtmlState::Preparing)
    ));

    // Prepare blocking HTML session with one valid PNG cid and one invalid SVG cid.
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    let mut cid_blobs = HashMap::new();
    cid_blobs.insert(String::from("<LOGO@EXAMPLE>"), png_bytes);
    cid_blobs.insert(
        String::from("evil-svg"),
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec(),
    );
    let session = prepare_html_session_blocking(
        html_body.to_owned(),
        Some(String::from("Plain fallback text")),
        cid_blobs,
    )
    .expect("blocking html session succeeds");

    assert_eq!(session.theme().max_width_px, 920);
    assert!(session.cid_image("logo@example").is_some());
    assert!(session.cid_image("evil-svg").is_none());
    assert_eq!(
        session.remote_image_urls(),
        &[String::from("https://cdn.example/remote.png")]
    );
    assert_eq!(
        session.stripped_css_remote_urls(),
        &[String::from("https://tracker.example/p.gif")]
    );

    let html_seq = state.message_view.html_seq;
    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid_html.clone(),
        Ok(session),
    ));
    match state.message_view.html_states.get(&mid_html) {
        Some(MessageHtmlState::Ready(prepared)) => {
            assert!(prepared.cid_handles.contains_key("logo@example"));
            assert!(!prepared.cid_handles.contains_key("evil-svg"));
        }
        other => panic!("expected Ready HTML session, got {other:?}"),
    }
    // Render view with both Ready HTML paper frame and empty selectable plain-text body.
    let _ = state.view();

    // Synthetic panic inside catch_unwind degrades cleanly to plain_fallback without crashing.
    let panic_res: Result<(), &'static str> =
        run_with_panic_containment(|| panic!("synthetic html render panic"));
    assert_eq!(panic_res, Err("html_render_panicked"));

    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid_html.clone(),
        Err("html_render_panicked"),
    ));
    assert!(matches!(
        state.message_view.html_states.get(&mid_html),
        Some(MessageHtmlState::DegradedPlain(text)) if text == "Plain fallback text"
    ));
    assert!(state.error_banner.is_none());
    let _ = state.view();

    // Oversized HTML (> 5 MB) fails prepare cleanly.
    let oversized = "x".repeat(mail_render::sanitize::MAX_RAW_HTML_BYTES + 1);
    assert!(prepare_html_session_blocking(oversized, None, HashMap::new()).is_err());

    // Hyperlink validation routing: https -> external opener, mailto -> internal effect,
    // dangerous schemes & UNC paths -> silent rejection.
    let _ = state.update(Message::OpenHyperlink(String::from(
        "https://example.com/a",
    )));
    assert_eq!(
        state.opened_external_urls,
        vec![String::from("https://example.com/a")]
    );
    assert!(state.last_mailto_effect.is_none());

    let _ = state.update(Message::OpenHyperlink(String::from(
        "mailto:alice@example.com?subject=Hi",
    )));
    assert_eq!(
        state.last_mailto_effect,
        Some(MailtoTarget {
            to: vec![String::from("alice@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: Some(String::from("Hi")),
            body: None,
        })
    );

    // The valid mailto opened the Composer; restore the reading view for fetch assertions.
    assert_eq!(state.surface, ActiveSurface::Composer);
    state.composer = None;
    state.surface = ActiveSurface::MessageView;

    let prev_mailto = state.last_mailto_effect.clone();
    for rejected in [
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
        "data:text/html,x",
        r"\\server\share\a.exe",
        "https://example.com/bad\r\n",
    ] {
        let _ = state.update(Message::OpenHyperlink(String::from(rejected)));
    }
    assert_eq!(state.opened_external_urls.len(), 1);
    assert_eq!(state.last_mailto_effect, prev_mailto);
    assert!(state.error_banner.is_none());

    // (a) BodyFetched with raw_html: Some(...) transitions to Preparing and spawns prep task.
    let mid_fetched = MessageId::new_v7();
    if let Some(d) = state.message_view.detail.as_mut() {
        d.messages.push(ThreadMessageDetail {
            message_id: mid_fetched.clone(),
            account_id: acct_id.clone(),
            standard_folder: StandardFolder::Inbox,
            from_name: String::from("Old"),
            from_address: String::from("old@example.test"),
            to_addresses: Vec::new(),
            cc_addresses: Vec::new(),
            subject: String::from("Old HTML"),
            snippet: String::new(),
            received_at: String::from("2025-01-01T10:00:00Z"),
            received_at_ms: 3_000,
            is_unread: false,
            is_starred: false,
            has_attachments: false,
            body_state: MessageBodyState::HeadersOnly,
            body_plain: String::new(),
            raw_plain: None,
            raw_html: None,
            attachments: Vec::new(),
        });
    }
    let fetch_seq = state.message_view.body_fetch_seq;
    let body_fetched_task = state.update(Message::BodyFetched(
        fetch_seq,
        mid_fetched.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid_fetched.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Fetched plain"),
            raw_plain: Some(String::from("Fetched plain")),
            raw_html: Some(String::from("<p>Fetched <b>HTML</b></p>")),
            snippet: String::from("Fetched plain"),
            has_attachments: false,
            attachments: Vec::new(),
        }),
    ));
    assert!(body_fetched_task.units() > 0);
    assert!(matches!(
        state.message_view.html_states.get(&mid_fetched),
        Some(MessageHtmlState::Preparing)
    ));

    // Duplicate BodyFetched for an already-prepared HTML message does not reset or re-spawn.
    let dup_task = state.update(Message::BodyFetched(
        fetch_seq,
        mid_fetched.clone(),
        Ok(FetchedBodyDetail {
            message_id: mid_fetched.clone(),
            body_state: MessageBodyState::Cached,
            body_plain: String::from("Fetched plain"),
            raw_plain: Some(String::from("Fetched plain")),
            raw_html: Some(String::from("<p>Fetched <b>HTML</b></p>")),
            snippet: String::from("Fetched plain"),
            has_attachments: false,
            attachments: Vec::new(),
        }),
    ));
    assert_eq!(dup_task.units(), 0);

    // (b) OpenHyperlink is ignored while a confirmation modal is open.
    state.message_view.folder = StandardFolder::Trash;
    let _ = state.update(Message::ReadingViewTriageRequested(
        ThreadTriageAction::ExpungeFromTrash,
    ));
    assert!(state.modal.is_some());
    let prev_urls_len = state.opened_external_urls.len();
    let _ = state.update(Message::OpenHyperlink(String::from(
        "https://blocked-by-modal.example/path",
    )));
    assert_eq!(state.opened_external_urls.len(), prev_urls_len);
    state.modal = None;

    // (c) Real OpenThread and BackFromMessageView transitions clear html_states and bump html_seq.
    let old_seq = state.message_view.html_seq;
    assert!(!state.message_view.html_states.is_empty());
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: ThreadId::new_v7(),
    });
    assert!(state.message_view.html_states.is_empty());
    assert_ne!(state.message_view.html_seq, old_seq);
    let _ = state.update(Message::HtmlSessionPrepared(
        old_seq,
        mid_fetched.clone(),
        Err("stale_ignored"),
    ));
    assert!(state.message_view.html_states.is_empty());

    let seq_before_back = state.message_view.html_seq;
    state
        .message_view
        .html_states
        .insert(mid_fetched.clone(), MessageHtmlState::Preparing);
    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.html_states.is_empty());
    assert_ne!(state.message_view.html_seq, seq_before_back);
    let _ = state.update(Message::HtmlSessionPrepared(
        seq_before_back,
        mid_fetched.clone(),
        Err("stale_after_back"),
    ));
    assert!(state.message_view.html_states.is_empty());

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn story_3_3_ephemeral_remote_images_plain_text_toggle_and_browser_fallback() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, paths, _creds, core) = rt.block_on(boot_test_core("msg-view-3-3", Ok(()), Ok(())));
    let mut snap = rt.block_on(core.snapshot()).expect("snap");
    let acct = dummy_account();
    let acct_id = acct.account_id.clone();
    snap.accounts = vec![acct];

    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    // 1. Plain-text-only thread omits HTML controls and ignores TogglePlainTextMode / OpenInBrowser.
    let tid_plain = ThreadId::new_v7();
    let mid_plain = MessageId::new_v7();
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid_plain.clone(),
    });
    let plain_detail = sample_detail(
        &acct_id,
        &tid_plain,
        &mid_plain,
        MessageBodyState::Cached,
        false,
    );
    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(plain_detail))));
    assert!(!state.message_view.has_html_messages());
    assert_eq!(state.update(Message::TogglePlainTextMode).units(), 0);
    assert!(!state.message_view.plain_text_mode);
    assert_eq!(state.update(Message::OpenInBrowser).units(), 0);
    let _ = state.view();

    // 2. HTML thread with blocked remote image: opt-in LoadRemoteImages -> RemoteImagesLoaded.
    let tid_html = ThreadId::new_v7();
    let mid_html = MessageId::new_v7();
    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid_html.clone(),
    });
    let html_body = r#"
        <style>@import url(https://evil.test/x.css); body { color: #222; position: fixed; }</style>
        <script>alert(1)</script>
        <p>Hello world</p>
        <img src="https://cdn.example/chart.png" alt="Chart">
    "#;
    let mut html_detail = sample_detail(
        &acct_id,
        &tid_html,
        &mid_html,
        MessageBodyState::Cached,
        false,
    );
    html_detail.messages[0].body_plain = String::from("Local plain text");
    html_detail.messages[0].raw_plain = Some(String::from("Local plain text"));
    html_detail.messages[0].raw_html = Some(html_body.to_owned());

    let seq = state.message_view.detail_seq;
    let _ = state.update(Message::ThreadDetailLoaded(seq, Ok(Some(html_detail))));
    assert!(state.message_view.has_html_messages());

    let session = prepare_html_session_blocking(
        html_body.to_owned(),
        Some(String::from("Local plain text")),
        HashMap::new(),
    )
    .expect("session prepared");
    let html_seq = state.message_view.html_seq;
    let _ = state.update(Message::HtmlSessionPrepared(
        html_seq,
        mid_html.clone(),
        Ok(session),
    ));

    // Before click: remote images not allowed and not loading.
    assert!(!state.message_view.allow_remote_images.contains(&mid_html));
    assert!(!state.message_view.loading_remote_images.contains(&mid_html));
    let _ = state.view();

    // Click Load images -> spawns fetch task and marks in-flight; duplicate click is a no-op.
    let load_task = state.update(Message::LoadRemoteImages(mid_html.clone()));
    assert!(load_task.units() > 0);
    assert!(state.message_view.loading_remote_images.contains(&mid_html));
    assert_eq!(
        state
            .update(Message::LoadRemoteImages(mid_html.clone()))
            .units(),
        0
    );

    // Offline / empty remote image fetch keeps `allow_remote_images` unset so `Load images`
    // remains visible and retryable, and surfaces a calm per-message notice.
    let remote_seq = state.message_view.remote_images_seq;
    let _ = state.update(Message::RemoteImagesLoaded(
        remote_seq,
        mid_html.clone(),
        Ok(HashMap::new()),
    ));
    assert!(!state.message_view.allow_remote_images.contains(&mid_html));
    assert!(!state.message_view.loading_remote_images.contains(&mid_html));
    assert_eq!(
        state
            .message_view
            .remote_image_notices
            .get(&mid_html)
            .copied(),
        Some(crate::app::message_view::REMOTE_IMAGES_UNAVAILABLE_NOTICE)
    );
    let _ = state.view();

    // Retry succeeds: clears notice and populates `allow_remote_images` + `remote_handles`.
    let retry_task = state.update(Message::LoadRemoteImages(mid_html.clone()));
    assert!(retry_task.units() > 0);
    assert!(
        !state
            .message_view
            .remote_image_notices
            .contains_key(&mid_html)
    );

    // Deliver validated PNG blob keyed by exact pre-redirect URL.
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let mut blobs = HashMap::new();
    blobs.insert(
        String::from("https://cdn.example/chart.png"),
        png_bytes.clone(),
    );
    let _ = state.update(Message::RemoteImagesLoaded(
        remote_seq,
        mid_html.clone(),
        Ok(blobs),
    ));
    assert!(state.message_view.allow_remote_images.contains(&mid_html));
    assert!(!state.message_view.loading_remote_images.contains(&mid_html));
    assert!(
        !state
            .message_view
            .remote_image_notices
            .contains_key(&mid_html)
    );
    if let Some(MessageHtmlState::Ready(prepared)) = state.message_view.html_states.get(&mid_html) {
        assert_eq!(
            prepared
                .session
                .remote_image("https://cdn.example/chart.png"),
            Some(png_bytes.as_slice())
        );
        assert!(
            prepared
                .remote_handles
                .contains_key("https://cdn.example/chart.png")
        );
    } else {
        panic!("expected Ready HTML state");
    }
    let _ = state.view();

    // 3. Plain-Text toggle switches cleanly with zero network tasks.
    assert_eq!(state.update(Message::TogglePlainTextMode).units(), 0);
    assert!(state.message_view.plain_text_mode);
    let _ = state.view();
    assert_eq!(state.update(Message::TogglePlainTextMode).units(), 0);
    assert!(!state.message_view.plain_text_mode);

    // 4. 1-click Open Original in Browser exports CSP-hardened tmp HTML snapshot and shows notice.
    let open_task = state.update(Message::OpenInBrowser);
    assert!(open_task.units() > 0);
    let exported_path = rt
        .block_on(core.export_browser_fallback_html(&acct_id, &mid_html, html_body.to_owned()))
        .expect("export browser fallback html");
    assert_eq!(exported_path.parent(), Some(paths.tmp_dir().as_path()));
    let exported_html = std::fs::read_to_string(&exported_path).expect("read exported html");
    assert!(exported_html.contains("no-referrer"));
    assert!(exported_html.contains(mail_render::sanitize::BROWSER_FALLBACK_CSP));
    assert!(!exported_html.to_ascii_lowercase().contains("<script"));
    assert!(!exported_html.to_ascii_lowercase().contains("@import"));

    let fb_seq = state.message_view.browser_fallback_seq;
    let _ = state.update(Message::BrowserFallbackExported(
        fb_seq,
        Ok(exported_path.clone()),
    ));
    assert_eq!(
        state.message_view.browser_fallback_notice.as_deref(),
        Some("Opened in browser · Scripts removed; browser may load images.")
    );
    assert_eq!(
        state.opened_external_urls.last().map(String::as_str),
        Some(exported_path.to_string_lossy().as_ref())
    );
    let _ = state.view();

    let _ = state.update(Message::DismissBrowserFallbackNotice);
    assert!(state.message_view.browser_fallback_notice.is_none());

    // Simulate OS opener failure: must NOT show success notice and must set error_banner.
    state.fail_next_local_open = true;
    let _ = state.update(Message::BrowserFallbackExported(
        fb_seq,
        Ok(exported_path.clone()),
    ));
    assert!(state.message_view.browser_fallback_notice.is_none());
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Unable to open browser.")
    );
    state.error_banner = None;

    // 5. OpenThread clears non-default ephemeral state, bumps sequences, and ignores stale callbacks.
    state
        .message_view
        .loading_remote_images
        .insert(mid_html.clone());
    state.message_view.plain_text_mode = true;
    state.message_view.browser_fallback_notice = Some(String::from("stale notice"));
    let old_remote_seq = state.message_view.remote_images_seq;
    let old_fb_seq = state.message_view.browser_fallback_seq;
    let opened_count_before = state.opened_external_urls.len();

    let _ = state.update(Message::OpenThread {
        account_id: acct_id.clone(),
        thread_id: tid_plain.clone(),
    });
    assert!(state.message_view.allow_remote_images.is_empty());
    assert!(state.message_view.loading_remote_images.is_empty());
    assert!(!state.message_view.plain_text_mode);
    assert!(state.message_view.browser_fallback_notice.is_none());
    assert!(state.message_view.remote_images_seq > old_remote_seq);
    assert!(state.message_view.browser_fallback_seq > old_fb_seq);

    // Stale RemoteImagesLoaded and BrowserFallbackExported with old sequences are ignored.
    let _ = state.update(Message::RemoteImagesLoaded(
        old_remote_seq,
        mid_html.clone(),
        Ok(HashMap::from([(
            String::from("https://cdn.example/chart.png"),
            png_bytes.clone(),
        )])),
    ));
    assert!(state.message_view.allow_remote_images.is_empty());
    let _ = state.update(Message::BrowserFallbackExported(
        old_fb_seq,
        Ok(exported_path.clone()),
    ));
    assert!(state.message_view.browser_fallback_notice.is_none());
    assert_eq!(state.opened_external_urls.len(), opened_count_before);

    // 6. Exiting thread clears non-default ephemeral state, bumps sequences, and ignores stale callbacks.
    state
        .message_view
        .allow_remote_images
        .insert(mid_html.clone());
    state
        .message_view
        .loading_remote_images
        .insert(mid_html.clone());
    state.message_view.plain_text_mode = true;
    state.message_view.browser_fallback_notice = Some(String::from("exit notice"));
    let pre_exit_remote_seq = state.message_view.remote_images_seq;
    let pre_exit_fb_seq = state.message_view.browser_fallback_seq;

    let _ = state.update(Message::BackFromMessageView);
    assert!(state.message_view.allow_remote_images.is_empty());
    assert!(state.message_view.loading_remote_images.is_empty());
    assert!(!state.message_view.plain_text_mode);
    assert!(state.message_view.browser_fallback_notice.is_none());
    assert!(state.message_view.remote_images_seq > pre_exit_remote_seq);
    assert!(state.message_view.browser_fallback_seq > pre_exit_fb_seq);

    let _ = state.update(Message::RemoteImagesLoaded(
        pre_exit_remote_seq,
        mid_html.clone(),
        Ok(HashMap::from([(
            String::from("https://cdn.example/chart.png"),
            png_bytes,
        )])),
    ));
    assert!(state.message_view.allow_remote_images.is_empty());
    let _ = state.update(Message::BrowserFallbackExported(
        pre_exit_fb_seq,
        Ok(exported_path),
    ));
    assert!(state.message_view.browser_fallback_notice.is_none());
    assert_eq!(state.opened_external_urls.len(), opened_count_before);

    rt.block_on(core.shutdown()).expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn mailto_link_drives_composer_prefill() {
    let (root, _paths, core, mut state) = state_with_account("ui-mailto-prefill").await;
    let account_id = state.active_account().expect("account").account_id.clone();
    state.surface = ActiveSurface::MessageView;
    state.message_view.account_id = Some(account_id);

    let task = state.update(Message::OpenHyperlink(String::from(
        "mailto:to@example.com?cc=cc@example.com&bcc=bcc@example.com&subject=Hello&body=World%20body",
    )));
    let created = drive_output(task).await;
    let _ = state.update(created);
    let draft_id = state
        .composer
        .as_ref()
        .expect("composer opened")
        .draft_id
        .clone();
    let draft = core
        .load_draft(&draft_id)
        .await
        .expect("load draft")
        .expect("draft");
    assert_eq!(draft.to_addrs, vec!["to@example.com"]);
    assert_eq!(draft.cc_addrs, vec!["cc@example.com"]);
    assert_eq!(draft.bcc_addrs, vec!["bcc@example.com"]);
    assert_eq!(draft.subject, "Hello");
    assert_eq!(draft.body_text, "World body");

    core.discard_draft(&draft_id).await.expect("discard");
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
