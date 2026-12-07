use std::path::PathBuf;
use std::process::Command;

const SENSITIVE_SENTINELS: [&str; 21] = [
    "SENTINEL_PASSWORD_5d1c",
    "SENTINEL_SECRET_5d1c",
    "SENTINEL_TOKEN_5d1c",
    "SENTINEL_CREDENTIAL_5d1c",
    "SENTINEL_SUBJECT_5d1c",
    "SENTINEL_FROM_5d1c",
    "SENTINEL_TO_5d1c",
    "SENTINEL_CC_5d1c",
    "SENTINEL_BCC_5d1c",
    "SENTINEL_ADDRESS_5d1c",
    "SENTINEL_EMAIL_5d1c",
    "SENTINEL_BODY_5d1c",
    "SENTINEL_TEXT_5d1c",
    "SENTINEL_QUERY_5d1c",
    "SENTINEL_FILENAME_5d1c",
    "SENTINEL_PATH_5d1c",
    "SENTINEL_URL_5d1c",
    "SENTINEL_SMTP_PASSWORD_5d1c",
    "SENTINEL_EMAIL_ADDRESS_5d1c",
    "SENTINEL_FROM_ADDRESS_5d1c",
    "SENTINEL_REMOTE_IMAGE_URL_5d1c",
];

const ALLOWED_ACCOUNT_ID: &str = "01937c00-0000-7000-8000-0000000000aa";
const ALLOWED_MESSAGE_ID: &str = "01937c00-0001-7000-8000-0000000000bb";

#[test]
fn init_logging_configures_file_sink_clamps_restricted_crates_and_redacts_panics() {
    if let Some(dir_os) = std::env::var_os("M41L_TEST_INIT_LOG_DIR") {
        let logs_dir = PathBuf::from(dir_os);
        let _writer = mail_core::logging::init_logging(&logs_dir).expect("init_logging");

        tracing::info!(target: "mail_core::boot", "init_logging_smoke_ok");
        tracing::info!(target: "rustls", "LEAK_RUSTLS_INFO");
        tracing::trace!(target: "async_imap", "LEAK_ASYNC_IMAP_TRACE");
        tracing::warn!(target: "rustls", "RUSTLS_WARN_ALLOWED");

        // TRACE-level privacy audit: every denylisted field carries a unique sentinel while
        // structural IDs, hosts, and ports must survive the formatter unchanged.
        tracing::trace!(
            target: "mail_core::privacy_audit",
            password = SENSITIVE_SENTINELS[0],
            secret = SENSITIVE_SENTINELS[1],
            token = SENSITIVE_SENTINELS[2],
            credential = SENSITIVE_SENTINELS[3],
            subject = SENSITIVE_SENTINELS[4],
            from = SENSITIVE_SENTINELS[5],
            to = SENSITIVE_SENTINELS[6],
            cc = SENSITIVE_SENTINELS[7],
            bcc = SENSITIVE_SENTINELS[8],
            address = SENSITIVE_SENTINELS[9],
            email = SENSITIVE_SENTINELS[10],
            body = SENSITIVE_SENTINELS[11],
            text = SENSITIVE_SENTINELS[12],
            query = SENSITIVE_SENTINELS[13],
            filename = SENSITIVE_SENTINELS[14],
            path = SENSITIVE_SENTINELS[15],
            url = SENSITIVE_SENTINELS[16],
            smtp_password = SENSITIVE_SENTINELS[17],
            email_address = SENSITIVE_SENTINELS[18],
            from_address = SENSITIVE_SENTINELS[19],
            remote_image_url = SENSITIVE_SENTINELS[20],
            account_id = %ALLOWED_ACCOUNT_ID,
            message_id = %ALLOWED_MESSAGE_ID,
            host = "imap.example.test",
            port = 993,
            "privacy_audit_probe"
        );

        let _ = std::panic::catch_unwind(|| {
            panic!("secret_password_alice@example.com");
        });
        return;
    }

    let dir = std::env::temp_dir().join(format!("m41l-init-log-{}", uuid::Uuid::new_v4()));
    let exe = std::env::current_exe().expect("current test binary");
    let status = Command::new(exe)
        .arg("--exact")
        .arg("init_logging_configures_file_sink_clamps_restricted_crates_and_redacts_panics")
        .env("M41L_TEST_INIT_LOG_DIR", &dir)
        .env("RUST_LOG", "trace,rustls=trace,async_imap=trace")
        .status()
        .expect("run init_logging child test");
    assert!(status.success(), "child test exited with failure: {status}");

    let log_text = std::fs::read_to_string(dir.join("m41-mail.log")).expect("read m41-mail.log");
    assert!(
        log_text.contains("init_logging_smoke_ok"),
        "log: {log_text}"
    );
    assert!(log_text.contains("RUSTLS_WARN_ALLOWED"), "log: {log_text}");
    assert!(log_text.contains("payload=[REDACTED]"), "log: {log_text}");
    assert!(
        !log_text.contains("LEAK_"),
        "restricted target leaked: {log_text}"
    );
    assert!(
        !log_text.contains("secret_password"),
        "panic secret leaked: {log_text}"
    );
    assert!(
        !log_text.contains("alice@example.com"),
        "panic email leaked: {log_text}"
    );

    assert!(
        log_text.contains("privacy_audit_probe"),
        "privacy audit event missing: {log_text}"
    );
    assert!(
        log_text.contains("[REDACTED]"),
        "no redaction marker in trace log: {log_text}"
    );
    assert!(
        log_text.contains("password=[REDACTED]")
            && log_text.contains("url=[REDACTED]")
            && log_text.contains("smtp_password=[REDACTED]")
            && log_text.contains("email_address=[REDACTED]")
            && log_text.contains("from_address=[REDACTED]")
            && log_text.contains("remote_image_url=[REDACTED]"),
        "structured field redaction missing: {log_text}"
    );
    for sentinel in SENSITIVE_SENTINELS {
        assert!(
            !log_text.contains(sentinel),
            "sensitive sentinel {sentinel} leaked: {log_text}"
        );
    }
    assert!(
        log_text.contains(ALLOWED_ACCOUNT_ID),
        "account id was redacted: {log_text}"
    );
    assert!(
        log_text.contains(ALLOWED_MESSAGE_ID),
        "message id was redacted: {log_text}"
    );
    assert!(
        log_text.contains("account_id=") && log_text.contains("message_id="),
        "allowed id fields missing: {log_text}"
    );
    assert!(
        log_text.contains("host=\"imap.example.test\""),
        "host missing: {log_text}"
    );
    assert!(log_text.contains("port=993"), "port missing: {log_text}");

    let _ = std::fs::remove_dir_all(&dir);
}
