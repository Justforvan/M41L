use std::path::PathBuf;
use std::process::Command;

#[test]
fn init_logging_configures_file_sink_clamps_restricted_crates_and_redacts_panics() {
    if let Some(dir_os) = std::env::var_os("M41L_TEST_INIT_LOG_DIR") {
        let logs_dir = PathBuf::from(dir_os);
        let _writer = mail_core::logging::init_logging(&logs_dir).expect("init_logging");

        tracing::info!(target: "mail_core::boot", "init_logging_smoke_ok");
        tracing::info!(target: "rustls", "LEAK_RUSTLS_INFO");
        tracing::trace!(target: "async_imap", "LEAK_ASYNC_IMAP_TRACE");
        tracing::warn!(target: "rustls", "RUSTLS_WARN_ALLOWED");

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
    assert!(log_text.contains("init_logging_smoke_ok"), "log: {log_text}");
    assert!(log_text.contains("RUSTLS_WARN_ALLOWED"), "log: {log_text}");
    assert!(log_text.contains("payload=[REDACTED]"), "log: {log_text}");
    assert!(!log_text.contains("LEAK_"), "restricted target leaked: {log_text}");
    assert!(!log_text.contains("secret_password"), "panic secret leaked: {log_text}");
    assert!(!log_text.contains("alice@example.com"), "panic email leaked: {log_text}");

    let _ = std::fs::remove_dir_all(&dir);
}
