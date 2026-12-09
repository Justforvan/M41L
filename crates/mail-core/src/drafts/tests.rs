use super::{
    MAX_REFERENCES, MAX_REFERENCES_BYTES, build_forward_body, build_references, forward_subject,
    match_identity, reply_seed, reply_subject,
};
use crate::domain::{
    AccountId, MessageBodyState, MessageId, SenderIdentity, SenderIdentityId, StandardFolder,
};
use crate::store::DraftSeedSource;

fn identity(name: &str, email: &str, is_default: bool) -> SenderIdentity {
    SenderIdentity {
        identity_id: SenderIdentityId::new_v7(),
        account_id: AccountId::new_v7(),
        display_name: name.to_owned(),
        email_address: email.to_owned(),
        is_default,
    }
}

fn source() -> DraftSeedSource {
    DraftSeedSource {
        message_id: MessageId::new_v7(),
        standard_folder: StandardFolder::Inbox,
        from_name: String::from("Alice"),
        from_address: String::from("alice@example.com"),
        to_addresses: vec![
            String::from("me@example.com"),
            String::from("team@example.com"),
        ],
        cc_addresses: vec![
            String::from("boss@example.com"),
            String::from("ME@example.com"),
        ],
        delivered_to: Some(String::from("me@example.com")),
        reply_to: Some(String::from("reply-one@example.com, reply-two@example.com")),
        rfc_message_id: Some(String::from("source@example.com")),
        references: vec![
            String::from("root@example.com"),
            String::from("prior@example.com"),
        ],
        subject: String::from("Quarterly review"),
        received_at: String::from("2026-12-01T10:00:00Z"),
        body_state: MessageBodyState::Cached,
        has_uid: true,
        body_plain: String::from("Plain source body."),
    }
}

#[test]
fn reply_prefers_reply_to_and_reply_all_strips_own_identities() {
    let identities = vec![
        identity("Me", "me@example.com", true),
        identity("Alias", "alias@example.com", false),
    ];
    let source = source();

    let reply = reply_seed(&source, &identities, false);
    assert_eq!(reply.to_addrs, vec!["reply-one@example.com"]);
    assert!(reply.cc_addrs.is_empty());
    assert_eq!(reply.subject, "Re: Quarterly review");
    assert_eq!(reply.in_reply_to.as_deref(), Some("source@example.com"));
    assert_eq!(
        reply.references_header.as_deref(),
        Some("root@example.com prior@example.com source@example.com")
    );
    assert_eq!(
        reply.sender_identity_id.as_ref(),
        Some(&identities[0].identity_id)
    );

    let reply_all = reply_seed(&source, &identities, true);
    assert_eq!(
        reply_all.to_addrs,
        vec![
            "reply-one@example.com",
            "reply-two@example.com",
            "team@example.com"
        ]
    );
    assert_eq!(reply_all.cc_addrs, vec!["boss@example.com"]);
    assert!(
        !reply_all
            .to_addrs
            .iter()
            .chain(reply_all.cc_addrs.iter())
            .any(|addr| addr.eq_ignore_ascii_case("me@example.com"))
    );
}

#[test]
fn reply_all_self_only_leaves_to_empty() {
    let identities = vec![identity("Me", "me@example.com", true)];
    let mut source = source();
    source.reply_to = None;
    source.from_address = String::from("me@example.com");
    source.to_addresses = vec![String::from("ME@example.com")];
    source.cc_addresses = Vec::new();

    let reply_all = reply_seed(&source, &identities, true);
    assert!(reply_all.to_addrs.is_empty());
    assert!(reply_all.cc_addrs.is_empty());
}

#[test]
fn identity_match_checks_to_then_delivered_to_then_default_then_first() {
    let default = identity("Default", "default@example.com", true);
    let alias = identity("Alias", "alias@example.com", false);
    let identities = vec![default.clone(), alias.clone()];

    assert_eq!(
        match_identity(
            &identities,
            &[String::from("ALIAS@example.com")],
            Some("someone@example.com")
        ),
        Some(alias.identity_id.clone())
    );
    assert_eq!(
        match_identity(
            &identities,
            &[String::from("someone@example.com")],
            Some("Default@example.com")
        ),
        Some(default.identity_id.clone())
    );
    assert_eq!(
        match_identity(&identities, &[], None),
        Some(default.identity_id.clone())
    );

    let only_alias = vec![identity("One", "one@example.com", false)];
    assert_eq!(
        match_identity(&only_alias, &[], None),
        Some(only_alias[0].identity_id.clone())
    );
}

#[test]
fn subject_prefixes_are_idempotent() {
    assert_eq!(reply_subject("Re: Hi"), "Re: Hi");
    assert_eq!(reply_subject("re: Hi"), "re: Hi");
    assert_eq!(reply_subject("Hi"), "Re: Hi");
    assert_eq!(reply_subject(""), "Re:");

    assert_eq!(forward_subject("Fwd: Hi"), "Fwd: Hi");
    assert_eq!(forward_subject("FW: Hi"), "FW: Hi");
    assert_eq!(forward_subject("Hi"), "Fwd: Hi");
    assert_eq!(forward_subject(""), "Fwd:");
}

#[test]
fn references_keep_latest_twenty_unique_ids_and_cap_bytes() {
    let prior: Vec<String> = (0..30).map(|i| format!("id-{i}@example.com")).collect();
    let refs = build_references(&prior, Some("source@example.com")).expect("refs");
    let ids: Vec<&str> = refs.split(' ').collect();
    assert_eq!(ids.len(), MAX_REFERENCES);
    assert_eq!(ids.last().copied(), Some("source@example.com"));
    assert_eq!(ids.first().copied(), Some("id-11@example.com"));
    assert!(ids.contains(&"source@example.com"));
    assert!(!ids.contains(&"id-10@example.com"));

    let huge: Vec<String> = (0..20)
        .map(|i| format!("{}-{i}@example.com", "x".repeat(300)))
        .collect();
    let refs = build_references(&huge, None).expect("refs");
    assert!(refs.len() <= MAX_REFERENCES_BYTES);
    assert!(refs.contains("@example.com"));

    // Mixed-case duplicates keep the newest occurrence and preserve its original casing.
    assert_eq!(
        build_references(
            &[String::from("<A@EX>"), String::from("<b@ex>")],
            Some("a@ex")
        )
        .as_deref(),
        Some("b@ex a@ex")
    );
    assert_eq!(
        build_references(
            &[
                String::from("<A@EX>"),
                String::from("<a@ex>"),
                String::from("<B@EX>"),
            ],
            None
        )
        .as_deref(),
        Some("a@ex B@EX")
    );
    assert_eq!(
        build_references(
            &[String::from("   "), String::from("bad\x07id@ex")],
            Some("<>")
        ),
        None
    );
}

#[test]
fn forward_body_strips_crlf_from_to_and_cc_addresses() {
    let mut source = source();
    source.to_addresses = vec![
        String::from("good@example.com\r\nBcc: injected@example.com"),
        String::from("second@example.com\nX-Injected: yes"),
    ];
    source.cc_addresses = vec![String::from("cc@example.com\r\nSubject: hijack")];
    let body = build_forward_body(&source);
    assert!(!body.contains('\r'));
    assert!(!body.contains("\nBcc:"));
    assert!(!body.contains("\nX-Injected:"));
    assert!(!body.contains("\nSubject: hijack"));
    assert!(body.contains("To: good@example.com  Bcc: injected@example.com"));
    assert!(body.contains("Cc: cc@example.com  Subject: hijack"));
}

#[test]
fn forward_body_contains_plain_header_block_and_source_body() {
    let source = source();
    let body = build_forward_body(&source);
    assert!(body.starts_with("Forwarded message\n"));
    assert!(body.contains("From: Alice <alice@example.com>"));
    assert!(body.contains("Date: 2026-12-01T10:00:00Z"));
    assert!(body.contains("Subject: Quarterly review"));
    assert!(body.contains("To: me@example.com, team@example.com"));
    assert!(body.contains("\n\nPlain source body.\n"));
    assert!(!body.contains('\r'));
}
