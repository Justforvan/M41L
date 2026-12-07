use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::Error as DeError;

use super::{
    AccountId, AccountSummary, AddAccountRequest, EnvelopeFromMode, ProviderKind, SenderIdentityId,
    SyncInterval, TlsMode, UpdateAccountConnectionRequest, consumer_domain_hint,
    derive_display_name, derive_sender_identity, is_duplicate_account, normalize_account_address,
    parse_recipient_lists, validate_account_request, validate_email_address, validate_host,
    validate_sender_identity_input, validate_update_account_connection_request,
};
use crate::credentials::SecretString;
use crate::error::CoreError;

fn sample_icloud_request() -> AddAccountRequest {
    AddAccountRequest {
        provider_kind: ProviderKind::ICloud,
        display_name: String::from("M41"),
        from_email: String::from("hello@m41domain.example"),
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("alice"),
        imap_password: SecretString::new("app-specific-password"),
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("alice@icloud.com"),
        smtp_password: SecretString::new("app-specific-password"),
    }
}

#[test]
fn id_deserialization_validates_uuids() {
    let acct = AccountId::new_v7();
    let ident = SenderIdentityId::new_v7();

    let acct_ok: Result<AccountId, DeError> =
        AccountId::deserialize(acct.as_str().into_deserializer());
    let ident_ok: Result<SenderIdentityId, DeError> =
        SenderIdentityId::deserialize(ident.as_str().into_deserializer());
    assert_eq!(acct_ok.expect("valid acct"), acct);
    assert_eq!(ident_ok.expect("valid ident"), ident);

    let empty_acct: Result<AccountId, DeError> = AccountId::deserialize("".into_deserializer());
    let bad_acct: Result<AccountId, DeError> =
        AccountId::deserialize("not-a-uuid".into_deserializer());
    let bad_ident: Result<SenderIdentityId, DeError> =
        SenderIdentityId::deserialize("bad".into_deserializer());
    assert!(empty_acct.is_err());
    assert!(bad_acct.is_err());
    assert!(bad_ident.is_err());
}

#[test]
fn icloud_custom_domain_login_is_accepted_locally() {
    let mut req = sample_icloud_request();
    assert!(validate_account_request(&req).is_ok());

    // Provider choice wins: a custom-domain Apple ID login is not a local validation failure.
    req.smtp_username = String::from("alice@custom.example");
    req.imap_username = String::from("alice@custom.example");
    assert!(validate_account_request(&req).is_ok());

    req.smtp_username = String::from("alice");
    assert!(validate_account_request(&req).is_ok());
}

#[test]
fn validates_from_email_host_port_and_passwords() {
    assert!(validate_email_address("hello@m41domain.example").is_ok());
    assert!(validate_email_address("user+tag.1@sub.m41domain.example").is_ok());
    assert!(validate_email_address("missing-at.example").is_err());
    assert!(validate_email_address("bad space@example.com").is_err());
    assert!(validate_email_address("crlf@example.com\r\n").is_err());
    assert!(validate_email_address("user@nodot").is_err());
    assert!(validate_email_address("a(b)@example.com").is_err());
    assert!(validate_email_address("a[b]@example.com").is_err());
    assert!(validate_email_address("a:b@example.com").is_err());
    assert!(validate_email_address("alíce@example.com").is_err());
    let local_65 = format!("{}@example.com", "a".repeat(65));
    assert!(validate_email_address(&local_65).is_err());
    let domain_254 = format!(
        "a@{}.{}.{}.{}.com",
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(63),
        "e".repeat(61)
    );
    assert!(validate_email_address(&domain_254).is_err());
    let total_255 = format!(
        "{}@{}.{}.{}.com",
        "a".repeat(64),
        "b".repeat(62),
        "c".repeat(62),
        "d".repeat(60)
    );
    assert_eq!(total_255.len(), 255);
    assert!(validate_email_address(&total_255).is_err());

    assert!(validate_host("imap.mail.me.com").is_ok());
    assert!(validate_host("localhost").is_ok());
    assert!(validate_host("127.0.0.1").is_ok());
    assert!(validate_host("").is_err());
    assert!(validate_host("bad host").is_err());
    assert!(validate_host("imap.example.com:993").is_err());
    assert!(validate_host("host\r\n").is_err());

    let mut req = sample_icloud_request();
    req.imap_port = 0;
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Invalid IMAP port"))
    );

    let mut req = sample_icloud_request();
    req.smtp_port = 0;
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Invalid SMTP port"))
    );

    let mut req = sample_icloud_request();
    req.from_email = String::from("bad\r\n@example.com");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Invalid From email address"))
    );

    let mut req = sample_icloud_request();
    req.imap_password = SecretString::new("🔐".repeat(501));
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation(
            "Password exceeds 1000 UTF-16 code units"
        ))
    );

    let mut req = sample_icloud_request();
    req.display_name = String::from("   ");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Name is required"))
    );

    let mut req = sample_icloud_request();
    req.display_name = String::from("Bad\r\nName");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Name is required"))
    );

    let mut req = sample_icloud_request();
    req.imap_username = String::from("  ");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("IMAP username is required"))
    );

    let mut req = sample_icloud_request();
    req.imap_username = String::from("alice\r\nLOGIN");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("IMAP username is required"))
    );

    let mut req = sample_icloud_request();
    req.provider_kind = ProviderKind::Custom;
    req.smtp_username = String::from("  ");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("SMTP username is required"))
    );

    let mut req = sample_icloud_request();
    req.provider_kind = ProviderKind::Custom;
    req.smtp_username = String::from("bob\nAUTH");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("SMTP username is required"))
    );

    let mut req = sample_icloud_request();
    req.smtp_password = SecretString::new("");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation("Password is required"))
    );

    let mut req = sample_icloud_request();
    req.smtp_password = SecretString::new("pass\0word");
    assert_eq!(
        validate_account_request(&req),
        Err(CoreError::Validation(
            "Password contains invalid control characters"
        ))
    );
}

#[test]
fn validates_update_account_connection_and_sender_identity_inputs() {
    let base = UpdateAccountConnectionRequest {
        account_id: AccountId::new_v7(),
        provider_kind: ProviderKind::ICloud,
        display_name: String::from("M41"),
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("alice"),
        imap_password: None,
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("alice@icloud.com"),
        smtp_password: None,
    };
    assert!(validate_update_account_connection_request(&base).is_ok());

    // Replacement password debug output must redact raw secret and validate rules.
    let mut with_pw = base.clone();
    with_pw.imap_password = Some(SecretString::new("new-secret-pw"));
    with_pw.smtp_password = Some(SecretString::new("new-secret-pw"));
    assert!(validate_update_account_connection_request(&with_pw).is_ok());
    assert!(!format!("{with_pw:?}").contains("new-secret-pw"));

    let mut bad_pw = base.clone();
    bad_pw.imap_password = Some(SecretString::new(""));
    assert_eq!(
        validate_update_account_connection_request(&bad_pw),
        Err(CoreError::Validation("Password is required"))
    );

    let mut bad_pw_ctrl = base.clone();
    bad_pw_ctrl.smtp_password = Some(SecretString::new("bad\npass"));
    assert_eq!(
        validate_update_account_connection_request(&bad_pw_ctrl),
        Err(CoreError::Validation(
            "Password contains invalid control characters"
        ))
    );

    let mut bad_pw_len = base.clone();
    bad_pw_len.imap_password = Some(SecretString::new("🔐".repeat(501)));
    assert_eq!(
        validate_update_account_connection_request(&bad_pw_len),
        Err(CoreError::Validation(
            "Password exceeds 1000 UTF-16 code units"
        ))
    );

    let mut custom_domain_icloud = base.clone();
    custom_domain_icloud.smtp_username = String::from("alice@custom.example");
    assert!(validate_update_account_connection_request(&custom_domain_icloud).is_ok());

    let mut bad_host = base.clone();
    bad_host.imap_host = String::from("bad host");
    assert_eq!(
        validate_update_account_connection_request(&bad_host),
        Err(CoreError::Validation("Invalid server host"))
    );

    let mut bad_port = base.clone();
    bad_port.smtp_port = 0;
    assert_eq!(
        validate_update_account_connection_request(&bad_port),
        Err(CoreError::Validation("Invalid SMTP port"))
    );

    let mut empty_name = base.clone();
    empty_name.display_name = String::from("  ");
    assert_eq!(
        validate_update_account_connection_request(&empty_name),
        Err(CoreError::Validation("Name is required"))
    );

    let mut empty_user = base;
    empty_user.imap_username = String::from("");
    assert_eq!(
        validate_update_account_connection_request(&empty_user),
        Err(CoreError::Validation("IMAP username is required"))
    );

    assert!(validate_sender_identity_input("Support", "support@m41domain.example").is_ok());
    assert_eq!(
        validate_sender_identity_input("  ", "support@m41domain.example"),
        Err(CoreError::Validation("Name is required"))
    );
    assert_eq!(
        validate_sender_identity_input("Bad\nName", "support@m41domain.example"),
        Err(CoreError::Validation("Name is required"))
    );
    assert_eq!(
        validate_sender_identity_input("Support", "not-an-email"),
        Err(CoreError::Validation("Invalid From email address"))
    );
}

#[test]
fn recipient_lists_split_validate_and_name_the_failing_field() {
    let parsed = parse_recipient_lists(
        &[
            String::from(" a@example.test, b@example.test "),
            String::from("a@example.test"),
        ],
        &[String::from("Name <cc@example.test>")],
        &[String::from("bcc@example.test; bcc2@example.test")],
    )
    .expect("valid recipients");
    assert_eq!(
        parsed.to,
        vec![
            String::from("a@example.test"),
            String::from("b@example.test")
        ]
    );
    assert_eq!(parsed.cc, vec![String::from("cc@example.test")]);
    assert_eq!(
        parsed.bcc,
        vec![
            String::from("bcc@example.test"),
            String::from("bcc2@example.test")
        ]
    );

    assert_eq!(
        parse_recipient_lists(&[String::from("not-an-email")], &[], &[]),
        Err(CoreError::Validation("Invalid To"))
    );
    assert_eq!(
        parse_recipient_lists(
            &[String::from("ok@example.test")],
            &[String::from("bad")],
            &[]
        ),
        Err(CoreError::Validation("Invalid Cc"))
    );
    assert_eq!(
        parse_recipient_lists(
            &[String::from("ok@example.test")],
            &[],
            &[String::from("bad")]
        ),
        Err(CoreError::Validation("Invalid Bcc"))
    );
    assert_eq!(
        parse_recipient_lists(&[], &[], &[]),
        Err(CoreError::Validation("Invalid To"))
    );
    let bcc_only = parse_recipient_lists(&[], &[], &[String::from("bcc@example.test")])
        .expect("Bcc-only recipients are valid");
    assert!(bcc_only.to.is_empty());
    assert!(bcc_only.cc.is_empty());
    assert_eq!(bcc_only.bcc, vec![String::from("bcc@example.test")]);
}

#[test]
fn recipient_lists_keep_quoted_separators_and_reject_multiple_angle_addrs() {
    let parsed = parse_recipient_lists(
        &[String::from(
            "\"Doe, John\" <john@example.test>, \"Doe; Jane\" <jane@example.test>; plain@example.test",
        )],
        &[],
        &[],
    )
    .expect("quoted separators are not list separators");
    assert_eq!(
        parsed.to,
        vec![
            String::from("john@example.test"),
            String::from("jane@example.test"),
            String::from("plain@example.test")
        ]
    );

    assert_eq!(
        parse_recipient_lists(
            &[String::from("A <a@example.test> B <b@example.test>")],
            &[],
            &[]
        ),
        Err(CoreError::Validation("Invalid To"))
    );
    assert_eq!(
        parse_recipient_lists(
            &[String::from("ok@example.test")],
            &[String::from("A <a@example.test> B <b@example.test>")],
            &[]
        ),
        Err(CoreError::Validation("Invalid Cc"))
    );
}

fn sample_account(imap_username: &str, smtp_username: &str) -> AccountSummary {
    AccountSummary {
        account_id: AccountId::new_v7(),
        display_name: String::from("Personal"),
        provider_kind: ProviderKind::ICloud,
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from(imap_username),
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from(smtp_username),
        auto_saves_sent: true,
        envelope_from_mode: EnvelopeFromMode::SenderIdentity,
        sync_interval: SyncInterval::Minutes5,
        notifications_enabled: true,
        sender_identities: Vec::new(),
        folder_mappings: Vec::new(),
        remote_folders: Vec::new(),
        initial_sync_completed: true,
    }
}

#[test]
fn derive_display_name_table_and_identity_invariant() {
    let cases = [
        ("m41.hello@icloud.com", "M41 Hello"),
        ("john+news@gmail.com", "John"),
        ("x@fastmail.com", "x"),
        ("4m41@domain.example", "4m41"),
        ("+tag@domain.example", "+tag"),
        ("  m41.hello@icloud.com  ", "M41 Hello"),
        ("first.last_name-here@example.com", "First Last Name Here"),
        ("a@example.com", "a"),
    ];
    for (email, expected) in cases {
        assert_eq!(derive_display_name(email), expected, "email {email}");
        let (name, from_email) = derive_sender_identity(email);
        assert_eq!(name, expected);
        assert_eq!(from_email, email.trim());
        assert!(
            validate_sender_identity_input(&name, &from_email).is_ok(),
            "derived identity must validate for {email}"
        );
    }

    // Every valid bare address derives a non-empty identity that passes the identity validator.
    for local in ["a", "ab", "a.b", "a_b", "a-b", "4m41", "+tag", "x.y+news"] {
        let email = format!("{local}@domain.example");
        assert!(
            validate_email_address(&email).is_ok(),
            "{email} must be valid"
        );
        let (name, from_email) = derive_sender_identity(&email);
        assert!(!name.trim().is_empty(), "{email} derived an empty name");
        assert!(validate_sender_identity_input(&name, &from_email).is_ok());
    }
}

#[test]
fn duplicate_normalization_compares_login_usernames_only() {
    assert_eq!(
        normalize_account_address("  Alice@ICloud.COM "),
        "alice@icloud.com"
    );
    let accounts = vec![
        sample_account("alice@icloud.com", "alice@icloud.com"),
        sample_account("bob@example.com", "bob-smtp@example.com"),
    ];
    assert!(is_duplicate_account(" ALICE@icloud.COM ", &accounts));
    assert!(is_duplicate_account("bob-smtp@example.com", &accounts));
    assert!(!is_duplicate_account("carol@example.com", &accounts));
    assert!(!is_duplicate_account("alice@icloud.com", &[]));

    // A Sender Identity match alone is not an Account login duplicate.
    let mut identity_only = sample_account("login@example.com", "login@example.com");
    identity_only.sender_identities.push(super::SenderIdentity {
        identity_id: SenderIdentityId::new_v7(),
        account_id: identity_only.account_id.clone(),
        display_name: String::from("Support"),
        email_address: String::from("support@m41domain.example"),
        is_default: false,
    });
    assert!(!is_duplicate_account(
        "support@m41domain.example",
        std::slice::from_ref(&identity_only)
    ));
    assert!(is_duplicate_account(
        "LOGIN@example.com",
        &[sample_account("login@example.com", "login@example.com")]
    ));
}

#[test]
fn consumer_domain_hint_is_advisory_and_valid_email_only() {
    assert_eq!(
        consumer_domain_hint("user@icloud.com"),
        Some(ProviderKind::ICloud)
    );
    assert_eq!(
        consumer_domain_hint(" User@Fastmail.COM "),
        Some(ProviderKind::Fastmail)
    );
    assert_eq!(
        consumer_domain_hint("user@gmail.com"),
        Some(ProviderKind::Gmail)
    );
    assert_eq!(consumer_domain_hint("user@custom.example"), None);
    assert_eq!(consumer_domain_hint("user@m41domain.example"), None);
    assert_eq!(consumer_domain_hint("not-an-email"), None);
    assert_eq!(consumer_domain_hint(""), None);
}

#[test]
fn debug_formatting_redacts_all_pii_bearing_domain_request_and_port_types() {
    use super::{
        AccountPreferenceUpdate, AccountRemovalInspection, AppSettings, AppSnapshot,
        AttachmentBlobState, AttachmentId, AttachmentSummary, DraftAttachment, DraftId, DraftKind,
        DraftListPage, DraftPrefill, DraftSummary, FetchedBodyDetail, FolderMapping,
        FolderMappingSource, LocalDraft, MailboxScope, MessageBodyState, MessageId,
        OutboxAttachment, OutboxId, OutboxItem, OutboxState, SaveDraftRequest, SenderIdentity,
        StandardFolder, ThreadDetail, ThreadId, ThreadListPage, ThreadListQuery, ThreadListRow,
        ThreadMessageDetail, ValidatedRecipients,
    };
    use crate::ports::NewMailToast;

    const SENTINELS: [&str; 37] = [
        "alice.pii@secret.example",
        "bob.recipient@secret.example",
        "carol.cc@secret.example",
        "dave.bcc@secret.example",
        "Secret Display Name",
        "Secret Account Name",
        "Secret Sender Name",
        "Secret From Name",
        "Confidential Subject Line",
        "Secret Body Preview",
        "Secret Plain Body Content",
        "Secret Raw Plain Text",
        "<p>Secret Raw HTML</p>",
        "Secret Draft Body Text",
        "Secret Mailto Body Text",
        "secret-search-query",
        "secret-invoice.pdf",
        "secret-draft-doc.pdf",
        "secret-outbox-doc.pdf",
        "C:\\Users\\secret\\attach.pdf",
        "C:\\Users\\secret\\outbox.pdf",
        "C:\\Users\\secret\\message.eml",
        "secret-imap-pass",
        "secret-smtp-pass",
        "secret-imap-user",
        "secret-smtp-user",
        "imap.secret-corp.example",
        "smtp.secret-corp.example",
        "Secret/Taxes 2026",
        "Secret/Medical Folder",
        "Secret/Mapped Folder",
        "msgid-outbox@secret-corp.example",
        "<reply-target@secret-corp.example>",
        "<ref-chain@secret-corp.example>",
        "Secret Identity Alias",
        "alias.pii@secret.example",
        "Secret Toast Sender",
    ];

    let assert_redacted = |label: &str, rendered: &str, expected_visible: &[&str]| {
        assert!(
            rendered.contains("[REDACTED]"),
            "{label} missing [REDACTED]: {rendered}"
        );
        for sentinel in SENTINELS {
            assert!(
                !rendered.contains(sentinel),
                "{label} leaked sentinel {sentinel:?}: {rendered}"
            );
        }
        for visible in expected_visible {
            assert!(
                rendered.contains(visible),
                "{label} missing diagnostic field {visible:?}: {rendered}"
            );
        }
    };

    let account_id = AccountId::new_v7();
    let identity_id = SenderIdentityId::new_v7();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let attachment_id = AttachmentId::new_v7();
    let draft_id = DraftId::new_v7();
    let outbox_id = OutboxId::new_v7();
    let ts = String::from("2026-12-07T12:34:56Z");

    let folder_mapping = FolderMapping {
        account_id: account_id.clone(),
        standard_folder: StandardFolder::Archive,
        remote_folder_name: String::from("Secret/Taxes 2026"),
        source: FolderMappingSource::ManualOverride,
    };
    assert_redacted(
        "FolderMapping",
        &format!("{folder_mapping:?}"),
        &[account_id.as_str(), "Archive", "ManualOverride"],
    );

    let sender_identity = SenderIdentity {
        identity_id: identity_id.clone(),
        account_id: account_id.clone(),
        display_name: String::from("Secret Identity Alias"),
        email_address: String::from("alias.pii@secret.example"),
        is_default: true,
    };
    assert_redacted(
        "SenderIdentity",
        &format!("{sender_identity:?}"),
        &[
            identity_id.as_str(),
            account_id.as_str(),
            "is_default: true",
        ],
    );

    let account_summary = AccountSummary {
        account_id: account_id.clone(),
        display_name: String::from("Secret Account Name"),
        provider_kind: ProviderKind::Custom,
        imap_host: String::from("imap.secret-corp.example"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("secret-imap-user"),
        smtp_host: String::from("smtp.secret-corp.example"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("secret-smtp-user"),
        auto_saves_sent: true,
        envelope_from_mode: EnvelopeFromMode::SenderIdentity,
        sync_interval: SyncInterval::Minutes5,
        notifications_enabled: true,
        sender_identities: vec![sender_identity.clone()],
        folder_mappings: vec![folder_mapping.clone()],
        remote_folders: vec![
            String::from("Secret/Taxes 2026"),
            String::from("Secret/Medical Folder"),
        ],
        initial_sync_completed: true,
    };
    assert_redacted(
        "AccountSummary",
        &format!("{account_summary:?}"),
        &[
            account_id.as_str(),
            identity_id.as_str(),
            "Custom",
            "993",
            "587",
            "ImplicitTls",
            "RequiredStartTls",
            "Minutes5",
            "len=2",
        ],
    );

    let thread_query_some = ThreadListQuery {
        scope: MailboxScope::Account(account_id.clone()),
        folder: StandardFolder::Inbox,
        unread_only: true,
        starred_only: false,
        search_query: Some(String::from("secret-search-query")),
        offset: 10,
        limit: 50,
    };
    assert_redacted(
        "ThreadListQuery(Some)",
        &format!("{thread_query_some:?}"),
        &[
            account_id.as_str(),
            "Inbox",
            "Some(\"[REDACTED]\")",
            "offset: 10",
            "limit: 50",
        ],
    );
    let thread_query_none = ThreadListQuery {
        search_query: None,
        ..thread_query_some
    };
    let rendered_query_none = format!("{thread_query_none:?}");
    assert!(rendered_query_none.contains("search_query: None"));
    assert!(rendered_query_none.contains(account_id.as_str()));

    let thread_row = ThreadListRow {
        thread_id: thread_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Secret Account Name"),
        sender_name: String::from("Secret Sender Name"),
        sender_address: String::from("alice.pii@secret.example"),
        subject: String::from("Confidential Subject Line"),
        snippet: String::from("Secret Body Preview"),
        latest_message_at: ts.clone(),
        latest_message_at_ms: 1_765_110_896_000,
        is_unread: true,
        is_starred: false,
        has_attachments: true,
        message_count: 3,
    };
    assert_redacted(
        "ThreadListRow",
        &format!("{thread_row:?}"),
        &[
            thread_id.as_str(),
            account_id.as_str(),
            ts.as_str(),
            "message_count: 3",
        ],
    );

    let thread_page = ThreadListPage {
        total_count: 1,
        unread_count: 1,
        offset: 0,
        rows: vec![thread_row],
    };
    assert_redacted(
        "ThreadListPage",
        &format!("{thread_page:?}"),
        &[thread_id.as_str(), "total_count: 1"],
    );

    let removal_inspection = AccountRemovalInspection {
        account_id: account_id.clone(),
        display_name: String::from("Secret Account Name"),
        unsent_drafts_count: 2,
        pending_outbox_count: 1,
    };
    assert_redacted(
        "AccountRemovalInspection",
        &format!("{removal_inspection:?}"),
        &[
            account_id.as_str(),
            "unsent_drafts_count: 2",
            "pending_outbox_count: 1",
        ],
    );

    let attachment_summary = AttachmentSummary {
        attachment_id: attachment_id.clone(),
        filename: String::from("secret-invoice.pdf"),
        mime_type: String::from("application/pdf"),
        size_bytes: 4096,
        blob_state: AttachmentBlobState::Cached,
    };
    assert_redacted(
        "AttachmentSummary",
        &format!("{attachment_summary:?}"),
        &[
            attachment_id.as_str(),
            "application/pdf",
            "size_bytes: 4096",
            "Cached",
        ],
    );

    let message_detail = ThreadMessageDetail {
        message_id: message_id.clone(),
        account_id: account_id.clone(),
        standard_folder: StandardFolder::Inbox,
        from_name: String::from("Secret From Name"),
        from_address: String::from("alice.pii@secret.example"),
        to_addresses: vec![String::from("bob.recipient@secret.example")],
        cc_addresses: vec![String::from("carol.cc@secret.example")],
        subject: String::from("Confidential Subject Line"),
        snippet: String::from("Secret Body Preview"),
        received_at: ts.clone(),
        received_at_ms: 1_765_110_896_000,
        is_unread: false,
        is_starred: true,
        has_attachments: true,
        body_state: MessageBodyState::Cached,
        body_plain: String::from("Secret Plain Body Content"),
        raw_plain: Some(String::from("Secret Raw Plain Text")),
        raw_html: Some(String::from("<p>Secret Raw HTML</p>")),
        attachments: vec![attachment_summary.clone()],
    };
    assert_redacted(
        "ThreadMessageDetail",
        &format!("{message_detail:?}"),
        &[
            message_id.as_str(),
            account_id.as_str(),
            attachment_id.as_str(),
            "Inbox",
            "Cached",
            "len=1",
            "raw_plain: Some(\"[REDACTED]\")",
            "raw_html: Some(\"[REDACTED]\")",
            ts.as_str(),
        ],
    );

    let thread_detail = ThreadDetail {
        thread_id: thread_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Secret Account Name"),
        subject: String::from("Confidential Subject Line"),
        is_unread: false,
        is_starred: true,
        messages: vec![message_detail],
    };
    assert_redacted(
        "ThreadDetail",
        &format!("{thread_detail:?}"),
        &[thread_id.as_str(), account_id.as_str(), message_id.as_str()],
    );

    let draft_attachment = DraftAttachment {
        attachment_id: attachment_id.clone(),
        filename: String::from("secret-draft-doc.pdf"),
        mime_type: String::from("application/pdf"),
        size_bytes: 2048,
        blob_path: String::from("C:\\Users\\secret\\attach.pdf"),
        blob_available: true,
    };
    assert_redacted(
        "DraftAttachment",
        &format!("{draft_attachment:?}"),
        &[
            attachment_id.as_str(),
            "application/pdf",
            "size_bytes: 2048",
            "blob_available: true",
        ],
    );

    let local_draft = LocalDraft {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        thread_id: Some(thread_id.clone()),
        draft_kind: DraftKind::Composer,
        sender_identity_id: Some(identity_id.clone()),
        to_addrs: vec![String::from("bob.recipient@secret.example")],
        cc_addrs: vec![String::from("carol.cc@secret.example")],
        bcc_addrs: vec![String::from("dave.bcc@secret.example")],
        subject: String::from("Confidential Subject Line"),
        body_text: String::from("Secret Draft Body Text"),
        in_reply_to: Some(String::from("<reply-target@secret-corp.example>")),
        references_header: Some(String::from("<ref-chain@secret-corp.example>")),
        attachments: vec![draft_attachment],
        updated_at: ts.clone(),
        updated_at_ms: 1_765_110_896_000,
    };
    assert_redacted(
        "LocalDraft",
        &format!("{local_draft:?}"),
        &[
            draft_id.as_str(),
            account_id.as_str(),
            thread_id.as_str(),
            identity_id.as_str(),
            attachment_id.as_str(),
            "Composer",
            "in_reply_to: Some(\"[REDACTED]\")",
            "references_header: Some(\"[REDACTED]\")",
            "len=1",
        ],
    );

    let draft_summary = DraftSummary {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        account_display_name: String::from("Secret Account Name"),
        thread_id: Some(thread_id.clone()),
        thread_folder: Some(StandardFolder::Inbox),
        draft_kind: DraftKind::QuickReply,
        subject: String::from("Confidential Subject Line"),
        to_addrs: vec![String::from("bob.recipient@secret.example")],
        has_attachments: true,
        updated_at: ts.clone(),
        updated_at_ms: 1_765_110_896_000,
    };
    assert_redacted(
        "DraftSummary",
        &format!("{draft_summary:?}"),
        &[
            draft_id.as_str(),
            account_id.as_str(),
            thread_id.as_str(),
            "QuickReply",
            "len=1",
        ],
    );

    let draft_page = DraftListPage {
        total_count: 1,
        offset: 0,
        rows: vec![draft_summary],
    };
    assert_redacted(
        "DraftListPage",
        &format!("{draft_page:?}"),
        &[draft_id.as_str(), "total_count: 1"],
    );

    let prefill_mailto = DraftPrefill::Mailto {
        to_addrs: vec![String::from("bob.recipient@secret.example")],
        cc_addrs: vec![String::from("carol.cc@secret.example")],
        bcc_addrs: vec![String::from("dave.bcc@secret.example")],
        subject: String::from("Confidential Subject Line"),
        body_text: String::from("Secret Mailto Body Text"),
    };
    assert_redacted(
        "DraftPrefill::Mailto",
        &format!("{prefill_mailto:?}"),
        &["Mailto", "len=1"],
    );
    let prefill_reply = DraftPrefill::Reply {
        thread_id: thread_id.clone(),
        source_message_id: Some(message_id.clone()),
    };
    let rendered_reply = format!("{prefill_reply:?}");
    assert!(rendered_reply.contains(thread_id.as_str()));
    assert!(rendered_reply.contains(message_id.as_str()));

    let save_draft = SaveDraftRequest {
        draft_id: draft_id.clone(),
        account_id: account_id.clone(),
        sender_identity_id: Some(identity_id.clone()),
        to_addrs: vec![String::from("bob.recipient@secret.example")],
        cc_addrs: vec![String::from("carol.cc@secret.example")],
        bcc_addrs: vec![String::from("dave.bcc@secret.example")],
        subject: String::from("Confidential Subject Line"),
        body_text: String::from("Secret Draft Body Text"),
    };
    assert_redacted(
        "SaveDraftRequest",
        &format!("{save_draft:?}"),
        &[
            draft_id.as_str(),
            account_id.as_str(),
            identity_id.as_str(),
            "len=1",
        ],
    );

    let outbox_attachment = OutboxAttachment {
        attachment_id: attachment_id.clone(),
        filename: String::from("secret-outbox-doc.pdf"),
        mime_type: String::from("application/pdf"),
        size_bytes: 8192,
        blob_path: String::from("C:\\Users\\secret\\outbox.pdf"),
    };
    assert_redacted(
        "OutboxAttachment",
        &format!("{outbox_attachment:?}"),
        &[
            attachment_id.as_str(),
            "application/pdf",
            "size_bytes: 8192",
        ],
    );

    let outbox_item = OutboxItem {
        outbox_id: outbox_id.clone(),
        account_id: account_id.clone(),
        thread_id: Some(thread_id.clone()),
        sender_identity_id: Some(identity_id.clone()),
        from_display_name: String::from("Secret From Name"),
        from_email: String::from("alice.pii@secret.example"),
        rfc_message_id: String::from("msgid-outbox@secret-corp.example"),
        subject: String::from("Confidential Subject Line"),
        to_addrs: vec![String::from("bob.recipient@secret.example")],
        cc_addrs: vec![String::from("carol.cc@secret.example")],
        bcc_addrs: vec![String::from("dave.bcc@secret.example")],
        state: OutboxState::Failed,
        error_code: Some(550),
        error_class: Some(String::from("smtp_rejected")),
        eml_blob_path: String::from("C:\\Users\\secret\\message.eml"),
        attachments: vec![outbox_attachment],
        created_at: ts.clone(),
        created_at_ms: 1_765_110_896_000,
        updated_at: ts.clone(),
        updated_at_ms: 1_765_110_896_000,
    };
    assert_redacted(
        "OutboxItem",
        &format!("{outbox_item:?}"),
        &[
            outbox_id.as_str(),
            account_id.as_str(),
            thread_id.as_str(),
            identity_id.as_str(),
            attachment_id.as_str(),
            "Failed",
            "550",
            "smtp_rejected",
            "len=1",
        ],
    );

    let app_snapshot = AppSnapshot {
        settings: AppSettings {
            global_notifications_enabled: true,
            default_account_id: Some(account_id.clone()),
            updated_at_ms: 1_765_110_896_000,
        },
        accounts: vec![account_summary],
        outbox_items: vec![outbox_item],
    };
    assert_redacted(
        "AppSnapshot",
        &format!("{app_snapshot:?}"),
        &[account_id.as_str(), outbox_id.as_str()],
    );

    let fetched_body = FetchedBodyDetail {
        message_id: message_id.clone(),
        body_state: MessageBodyState::Cached,
        body_plain: String::from("Secret Plain Body Content"),
        raw_plain: Some(String::from("Secret Raw Plain Text")),
        raw_html: Some(String::from("<p>Secret Raw HTML</p>")),
        snippet: String::from("Secret Body Preview"),
        has_attachments: true,
        attachments: vec![attachment_summary],
    };
    assert_redacted(
        "FetchedBodyDetail",
        &format!("{fetched_body:?}"),
        &[
            message_id.as_str(),
            attachment_id.as_str(),
            "Cached",
            "raw_plain: Some(\"[REDACTED]\")",
            "raw_html: Some(\"[REDACTED]\")",
        ],
    );

    let add_account = AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from("Secret Display Name"),
        from_email: String::from("alice.pii@secret.example"),
        imap_host: String::from("imap.secret-corp.example"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("secret-imap-user"),
        imap_password: SecretString::new("secret-imap-pass"),
        smtp_host: String::from("smtp.secret-corp.example"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("secret-smtp-user"),
        smtp_password: SecretString::new("secret-smtp-pass"),
    };
    assert_redacted(
        "AddAccountRequest",
        &format!("{add_account:?}"),
        &["Custom", "993", "587", "ImplicitTls", "RequiredStartTls"],
    );

    let update_account = UpdateAccountConnectionRequest {
        account_id: account_id.clone(),
        provider_kind: ProviderKind::Fastmail,
        display_name: String::from("Secret Display Name"),
        imap_host: String::from("imap.secret-corp.example"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("secret-imap-user"),
        imap_password: Some(SecretString::new("secret-imap-pass")),
        smtp_host: String::from("smtp.secret-corp.example"),
        smtp_port: 465,
        smtp_tls_mode: TlsMode::ImplicitTls,
        smtp_username: String::from("secret-smtp-user"),
        smtp_password: None,
    };
    assert_redacted(
        "UpdateAccountConnectionRequest",
        &format!("{update_account:?}"),
        &[
            account_id.as_str(),
            "Fastmail",
            "993",
            "465",
            "imap_password: Some([REDACTED])",
            "smtp_password: None",
        ],
    );

    let pref_add_identity = AccountPreferenceUpdate::AddSenderIdentity {
        display_name: String::from("Secret Identity Alias"),
        email_address: String::from("alias.pii@secret.example"),
    };
    assert_redacted(
        "AccountPreferenceUpdate::AddSenderIdentity",
        &format!("{pref_add_identity:?}"),
        &["AddSenderIdentity"],
    );

    let pref_folder_some = AccountPreferenceUpdate::SetFolderMapping {
        standard_folder: StandardFolder::Sent,
        remote_folder_name: Some(String::from("Secret/Mapped Folder")),
    };
    assert_redacted(
        "AccountPreferenceUpdate::SetFolderMapping(Some)",
        &format!("{pref_folder_some:?}"),
        &["SetFolderMapping", "Sent", "Some(\"[REDACTED]\")"],
    );
    let pref_folder_none = AccountPreferenceUpdate::SetFolderMapping {
        standard_folder: StandardFolder::Trash,
        remote_folder_name: None,
    };
    let rendered_pref_none = format!("{pref_folder_none:?}");
    assert!(rendered_pref_none.contains("Trash"));
    assert!(rendered_pref_none.contains("remote_folder_name: None"));

    let validated_recipients = ValidatedRecipients {
        to: vec![
            String::from("alice.pii@secret.example"),
            String::from("bob.recipient@secret.example"),
        ],
        cc: vec![String::from("carol.cc@secret.example")],
        bcc: vec![String::from("dave.bcc@secret.example")],
    };
    assert_redacted(
        "ValidatedRecipients",
        &format!("{validated_recipients:?}"),
        &["len=2", "len=1"],
    );

    let toast = NewMailToast {
        thread_id: thread_id.clone(),
        sender_display_name: String::from("Secret Toast Sender"),
        subject: String::from("Confidential Subject Line"),
    };
    assert_redacted("NewMailToast", &format!("{toast:?}"), &[thread_id.as_str()]);
}
