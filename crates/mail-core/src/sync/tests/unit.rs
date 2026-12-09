use super::*;

#[test]
fn folder_mapping_precedence_and_canonical_inbox_and_no_drafts() {
    let acct_id = AccountId::new_v7();
    let discovered = vec![
        RemoteMailbox {
            name: String::from("inbox"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Sent Items"),
            special_use: Some(SpecialUse::Sent),
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Sent"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("CustomSent"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Archive"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Deleted"),
            special_use: Some(SpecialUse::Trash),
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Junk"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Drafts"),
            special_use: None,
            selectable: true,
        },
    ];

    let mut manual = HashMap::new();
    manual.insert(StandardFolder::Sent, String::from("CustomSent"));

    let resolved = resolve_folder_mappings(&acct_id, ProviderKind::Custom, &discovered, &manual);
    assert_eq!(resolved.len(), 5);
    assert!(
        resolved
            .iter()
            .all(|m| m.standard_folder != StandardFolder::Drafts)
    );

    let by_sf: HashMap<_, _> = resolved
        .iter()
        .map(|m| (m.standard_folder, (m.remote_folder_name.as_str(), m.source)))
        .collect();
    assert_eq!(
        by_sf[&StandardFolder::Inbox],
        ("INBOX", FolderMappingSource::PresetFallback)
    );
    assert_eq!(
        by_sf[&StandardFolder::Sent],
        ("CustomSent", FolderMappingSource::ManualOverride)
    );
    assert_eq!(
        by_sf[&StandardFolder::Trash],
        ("Deleted", FolderMappingSource::SpecialUse)
    );
    assert_eq!(
        by_sf[&StandardFolder::Archive],
        ("Archive", FolderMappingSource::PresetFallback)
    );
    assert_eq!(
        by_sf[&StandardFolder::Junk],
        ("Junk", FolderMappingSource::PresetFallback)
    );
}

#[test]
fn jwz_lite_normalization_cycle_breaking_and_earliest_uuidv7_merge() {
    assert_eq!(
        normalize_message_id("  <abc@example.com>  ").as_deref(),
        Some("abc@example.com")
    );
    assert_eq!(normalize_message_id("<>"), None);

    // Self-reference and duplicates must be stripped without infinite loops.
    let refs = parse_reference_ids(&["<self@x> <a@x> <b@x> <a@x> <self@x>"], Some("<self@x>"));
    assert_eq!(refs, vec!["a@x", "b@x"]);

    // Case-insensitive dedup keeps first token casing, breaks mixed-case self cycles, and rejects control/blank IDs.
    let mixed = parse_reference_ids(&["<A@EX>", "<a@ex>", "<S@EX>"], Some("s@ex"));
    assert_eq!(mixed, vec!["A@EX"]);
    let unbracketed = parse_reference_ids(&["A@EX a@ex S@EX bad\x07id@ex   "], Some("<s@ex>"));
    assert_eq!(unbracketed, vec!["A@EX"]);
    let control_and_blank = parse_reference_ids(&["< >", "<bad\x00id@ex>", "<OK@EX>"], None);
    assert_eq!(control_and_blank, vec!["OK@EX"]);

    let t1 = ThreadId::parse("01900000-0000-7000-8000-000000000001").unwrap();
    let t2 = ThreadId::parse("01900000-0000-7000-8000-000000000002").unwrap();
    let t3 = ThreadId::parse("01900000-0000-7000-8000-000000000003").unwrap();
    let res = resolve_thread_candidates(&[t3.clone(), t1.clone(), t2.clone(), t1.clone()]);
    assert_eq!(res.surviving_thread_id, t1);
    assert_eq!(res.merged_thread_ids, vec![t2, t3]);
    assert!(!res.created_new_thread);
}

#[test]
fn ingestion_enforces_90d_25mb_nesting_and_200_attachment_caps() {
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;
    let old_120d = now_ms - 120 * 24 * 60 * 60 * 1000;

    // 1. Recent message with inline cid:logo + non-inline PDF attachment.
    let multipart = concat!(
        "From: Alice <alice@example.com>\r\n",
        "To: bob@example.com\r\n",
        "Message-ID: <m1@example.com>\r\n",
        "Delivered-To: bob+tag@example.com\r\n",
        "Reply-To: reply@example.com, second-reply@example.com\r\n",
        "Subject: Welcome\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n",
        "--mix\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Hello,\r\n   world!\u{202E}\r\n",
        "--mix\r\n",
        "Content-Type: image/png; name=\"logo.png\"\r\n",
        "Content-ID: <logo@cid>\r\n",
        "Content-Disposition: inline; filename=\"logo.png\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "iVBORw0KGgo=\r\n",
        "--mix\r\n",
        "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "JVBERi0xLjQ=\r\n",
        "--mix--\r\n"
    );
    let parsed_recent = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("inbox"),
            uidvalidity: 1,
            uid: 10,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: multipart.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_recent.remote_folder_name, "INBOX");
    assert_eq!(parsed_recent.body_state, BodyState::Cached);
    assert_eq!(parsed_recent.snippet, "Hello, world!");
    assert_eq!(
        parsed_recent.delivered_to.as_deref(),
        Some("bob+tag@example.com")
    );
    assert_eq!(
        parsed_recent.reply_to.as_deref(),
        Some("reply@example.com, second-reply@example.com")
    );
    assert!(parsed_recent.has_attachments);
    assert_eq!(parsed_recent.attachments.len(), 2);

    let inline_att = parsed_recent
        .attachments
        .iter()
        .find(|a| a.is_inline)
        .expect("inline cid part");
    assert_eq!(inline_att.content_id.as_deref(), Some("logo@cid"));
    assert_eq!(inline_att.blob_state, BlobState::Cached);
    assert!(inline_att.blob_uuid.is_some());
    assert!(inline_att.inline_bytes.is_some());

    let remote_att = parsed_recent
        .attachments
        .iter()
        .find(|a| !a.is_inline)
        .expect("non-inline attachment");
    assert_eq!(remote_att.filename, "doc.pdf");
    assert_eq!(remote_att.blob_state, BlobState::RemoteOnly);
    assert!(remote_att.blob_uuid.is_none());

    // 2. >90d message -> HeadersOnly.
    let parsed_old = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 11,
            internal_date_ms: Some(old_120d),
            size_bytes: 2048,
            is_unread: false,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"TEXT\" \"PLAIN\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_old.body_state, BodyState::HeadersOnly);
    assert!(parsed_old.raw_plain.is_none());
    assert!(parsed_old.attachments.is_empty());

    // 3. 30 MB message -> HeadersOnly.
    let parsed_oversized = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 12,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: 30 * 1024 * 1024,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_oversized.body_state, BodyState::HeadersOnly);

    // 4. >200 attachments capped safely at 200 without panic.
    let mut huge_mime = String::from(
        "From: a@example.com\r\nSubject: Many\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
    );
    for i in 0..215 {
        huge_mime.push_str(&format!(
            "--b\r\nContent-Type: application/octet-stream; name=\"f{i}.bin\"\r\nContent-Disposition: attachment; filename=\"f{i}.bin\"\r\n\r\nAA==\r\n"
        ));
    }
    huge_mime.push_str("--b--\r\n");
    let parsed_many = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 13,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: huge_mime.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: huge_mime.into_bytes(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_many.attachments.len(), MAX_ATTACHMENTS_PER_MESSAGE);
}

#[test]
fn special_use_two_pass_and_html_snippet_and_rfc3501_sections_work() {
    // 1. SpecialUse for a later folder (Trash) must not be stolen by earlier folder's PresetFallback (Archive).
    let acct_id = AccountId::new_v7();
    let discovered = vec![
        RemoteMailbox {
            name: String::from("INBOX"),
            special_use: None,
            selectable: true,
        },
        // Named "Archive" (matches Custom PresetFallback for Archive) yet carries \Trash SpecialUse!
        RemoteMailbox {
            name: String::from("Archive"),
            special_use: Some(SpecialUse::Trash),
            selectable: true,
        },
    ];
    let resolved =
        resolve_folder_mappings(&acct_id, ProviderKind::Custom, &discovered, &HashMap::new());
    let trash = resolved
        .iter()
        .find(|m| m.standard_folder == StandardFolder::Trash)
        .expect("Trash mapped via SpecialUse");
    assert_eq!(trash.remote_folder_name, "Archive");
    assert_eq!(trash.source, FolderMappingSource::SpecialUse);
    assert!(
        resolved
            .iter()
            .all(|m| m.standard_folder != StandardFolder::Archive),
        "PresetFallback must not steal \\Trash mailbox"
    );

    // 2. HTML-only message strips <style>/<script>/tags for preview snippet + nested dotted section paths.
    let now_ms = Timestamp::now().as_millisecond();
    let html_and_nested = concat!(
        "From: bob@example.com\r\n",
        "Subject: HTML & Nested\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
        "--outer\r\n",
        "Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n",
        "--inner\r\n",
        "Content-Type: text/html; charset=utf-8\r\n\r\n",
        "<html><head><style>body { color: red; }</style><script>alert(1)</script></head>\
         <body><p>Hello &amp; <b>world</b>&nbsp;!</p></body></html>\r\n",
        "--inner\r\n",
        "Content-Type: application/pdf; name=\"inner.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"inner.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "JVBERi0xLjQ=\r\n",
        "--inner--\r\n",
        "--outer\r\n",
        "Content-Type: message/rfc822\r\n",
        "Content-Disposition: attachment; filename=\"fwd.eml\"\r\n\r\n",
        "From: c@example.com\r\nSubject: Inner\r\n\r\nInner body\r\n",
        "--outer--\r\n"
    );
    let parsed = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 1,
            internal_date_ms: Some(now_ms),
            size_bytes: html_and_nested.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: html_and_nested.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed.snippet, "Hello & world !");
    let pdf = parsed
        .attachments
        .iter()
        .find(|a| a.filename == "inner.pdf")
        .expect("nested pdf");
    assert_eq!(pdf.imap_section.as_deref(), Some("1.2"));
    let fwd = parsed
        .attachments
        .iter()
        .find(|a| a.mime_type.eq_ignore_ascii_case("message/rfc822"))
        .expect("nested rfc822");
    assert_eq!(fwd.imap_section.as_deref(), Some("2"));
    assert!(
        fwd.size_bytes > 0,
        "PartKind::Message must populate size_bytes"
    );
}

#[test]
fn html_snippet_stripper_handles_multibyte_utf8_after_lt_and_amp() {
    let now_ms = Timestamp::now().as_millisecond();
    let raw_html_email = concat!(
        "From: alice@example.com\r\n",
        "To: bob@example.com\r\n",
        "Subject: UTF-8 HTML\r\n",
        "Message-ID: <utf8-html@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "\r\n",
        "<style>body{color:red}</style><日本語>Hello &日本語 & café &amp; world</日本語>",
    );
    let parsed = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 1,
            internal_date_ms: Some(now_ms),
            size_bytes: raw_html_email.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: raw_html_email.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert!(
        !parsed.snippet.contains("color:red"),
        "style block must be stripped: {}",
        parsed.snippet
    );
    assert!(
        parsed.snippet.contains("Hello &日本語 & café & world"),
        "multibyte UTF-8 text and entities must decode without panic: {}",
        parsed.snippet
    );
}

#[test]
fn extract_attachment_bytes_by_section_covers_nested_multipart_rfc822_and_metadata_fallback() {
    use super::super::ingest::extract_attachment_bytes_by_section;

    let raw_nested = concat!(
        "From: alice@example.com\r\n",
        "To: bob@example.com\r\n",
        "Subject: Nested MIME\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
        "\r\n",
        "--outer\r\n",
        "Content-Type: multipart/related; boundary=\"inner\"\r\n",
        "\r\n",
        "--inner\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Hello\r\n",
        "--inner\r\n",
        "Content-Type: application/pdf; name=\"nested.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"nested.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "aGVsbG8gcGRmIQ==\r\n",
        "--inner--\r\n",
        "--outer\r\n",
        "Content-Type: message/rfc822; name=\"forwarded.eml\"\r\n",
        "Content-Disposition: attachment; filename=\"forwarded.eml\"\r\n",
        "\r\n",
        "From: orig@example.com\r\n",
        "Subject: Original\r\n",
        "\r\n",
        "Forwarded body.\r\n",
        "--outer--\r\n"
    )
    .as_bytes();

    // 1. Nested multipart dotted section "1.2".
    let nested_bytes =
        extract_attachment_bytes_by_section(raw_nested, "1.2", "nested.pdf", "application/pdf")
            .expect("nested section 1.2");
    assert_eq!(nested_bytes, b"hello pdf!");

    // 2. Embedded `message/rfc822` (`PartKind::Message`) at section "2".
    let rfc822_bytes =
        extract_attachment_bytes_by_section(raw_nested, "2", "forwarded.eml", "message/rfc822")
            .expect("message/rfc822 section 2");
    assert!(
        String::from_utf8_lossy(&rfc822_bytes).contains("Forwarded body."),
        "expected raw forwarded rfc822 bytes"
    );

    // 3. Empty `imap_section` falls back to `(expected_filename, expected_mime)` match.
    let fallback_bytes =
        extract_attachment_bytes_by_section(raw_nested, "", "nested.pdf", "application/pdf")
            .expect("empty section metadata fallback");
    assert_eq!(fallback_bytes, b"hello pdf!");

    // 4. Metadata fallback skips earlier inline `cid:` part sharing filename + MIME.
    let raw_cid_collision = concat!(
        "From: alice@example.com\r\n",
        "Subject: CID Collision\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
        "\r\n",
        "--mix\r\n",
        "Content-Type: image/png; name=\"logo.png\"\r\n",
        "Content-ID: <logo@example.com>\r\n",
        "Content-Disposition: inline; filename=\"logo.png\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "SU5MSU5FLUxPR08=\r\n",
        "--mix\r\n",
        "Content-Type: image/png; name=\"logo.png\"\r\n",
        "Content-Disposition: attachment; filename=\"logo.png\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "QVRUQUNIUU1FTlQtTE9HTw==\r\n",
        "--mix--\r\n"
    )
    .as_bytes();
    let non_inline_bytes =
        extract_attachment_bytes_by_section(raw_cid_collision, "", "logo.png", "image/png")
            .expect("fallback must match non-inline attachment, not inline cid");
    assert_eq!(non_inline_bytes, b"ATTACHQMENT-LOGO");
}
