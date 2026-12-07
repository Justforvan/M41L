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
