use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use super::{drive_mock_imap_post_tls, test_tls_acceptor, test_trusted_client_config};
use crate::credentials::SecretString;
use crate::domain::TlsMode;
use crate::error::CoreError;
use crate::net::imap::extract_capability_code;
use crate::net::{
    ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend,
};

#[test]
fn extract_capability_code_handles_non_ascii_and_word_boundaries() {
    // Multi-byte UTF-8 crossing byte index 10 must never panic.
    assert_eq!(extract_capability_code("a001 OK [aééééé] ready"), None);
    assert_eq!(extract_capability_code("a001 OK [ééééééé] ready"), None);
    assert_eq!(extract_capability_code("a001 OK [CAPABILITYX STARTTLS]"), None);
    assert_eq!(extract_capability_code("a001 OK [CAPABILITY]"), Some(""));
    assert_eq!(
        extract_capability_code("a001 OK [capability IMAP4rev1 STARTTLS]"),
        Some(" IMAP4rev1 STARTTLS")
    );
}

#[tokio::test]
async fn imap_starttls_downgrade_aborts_without_sending_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN] Mock\r\n")
            .await
            .expect("greeting");
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            captured_srv.lock().await.push_str(&line);
            if line.to_ascii_uppercase().contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 AUTH=PLAIN\r\na001 OK CAPABILITY completed\r\n")
                    .await;
            }
            line.clear();
        }
    });

    let backend = RustlsImapBackend::with_timeout(Duration::from_secs(5));
    let params = ConnectionParams {
        host: String::from("127.0.0.1"),
        port,
        tls_mode: TlsMode::RequiredStartTls,
        username: String::from("alice@example.test"),
        password: SecretString::new("super-secret-password"),
    };

    let err = backend
        .verify_connection(&params)
        .await
        .expect_err("missing STARTTLS must abort");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("127.0.0.1"),
            port,
            reason: "starttls_unavailable",
        }
    );

    let _ = server.await;
    let wire = captured.lock().await;
    assert!(!wire.contains("LOGIN"), "client must never send LOGIN in cleartext");
    assert!(
        !wire.contains("super-secret-password"),
        "client must never leak password in cleartext"
    );
}

#[tokio::test]
async fn imap_starttls_rejected_response_aborts_without_sending_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(b"* OK Mock\r\n")
            .await
            .expect("greeting");
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            captured_srv.lock().await.push_str(&line);
            let upper = line.to_ascii_uppercase();
            if upper.contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\na001 OK\r\n")
                    .await;
            } else if upper.contains("STARTTLS") {
                let _ = reader
                    .get_mut()
                    .write_all(b"a002 NO STARTTLS disabled\r\n")
                    .await;
            }
            line.clear();
        }
    });

    let backend = RustlsImapBackend::with_timeout(Duration::from_secs(5));
    let params = ConnectionParams {
        host: String::from("127.0.0.1"),
        port,
        tls_mode: TlsMode::RequiredStartTls,
        username: String::from("alice@example.test"),
        password: SecretString::new("super-secret-password"),
    };

    let err = backend
        .verify_connection(&params)
        .await
        .expect_err("rejected STARTTLS must abort");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("127.0.0.1"),
            port,
            reason: "starttls_unavailable",
        }
    );

    let _ = server.await;
    let wire = captured.lock().await;
    assert!(!wire.contains("LOGIN"));
    assert!(!wire.contains("super-secret-password"));
}

#[tokio::test]
async fn imap_pre_starttls_pipelined_data_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(b"* OK Mock\r\n")
            .await
            .expect("greeting");
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            captured_srv.lock().await.push_str(&line);
            let upper = line.to_ascii_uppercase();
            if upper.contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\na001 OK\r\n")
                    .await;
            } else if upper.contains("STARTTLS") {
                // Pipeline injected plaintext bytes immediately after OK Begin TLS in one TCP write.
                let _ = reader
                    .get_mut()
                    .write_all(b"a002 OK Begin TLS\r\n* BYE injected plaintext\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
            }
            line.clear();
        }
    });

    let backend = RustlsImapBackend::with_timeout(Duration::from_secs(5));
    let params = ConnectionParams {
        host: String::from("127.0.0.1"),
        port,
        tls_mode: TlsMode::RequiredStartTls,
        username: String::from("alice@example.test"),
        password: SecretString::new("super-secret-password"),
    };

    let err = backend
        .verify_connection(&params)
        .await
        .expect_err("pipelined bytes after STARTTLS must fail");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("127.0.0.1"),
            port,
            reason: "pre_starttls_pipelined_data",
        }
    );

    let _ = server.await;
    let wire = captured.lock().await;
    assert!(!wire.contains("LOGIN"));
    assert!(!wire.contains("super-secret-password"));
}

#[tokio::test]
async fn untrusted_self_signed_tls_cert_is_rejected_for_imap_and_smtp() {
    let acceptor = test_tls_acceptor();

    // 1. Implicit TLS IMAP server with untrusted self-signed cert.
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind imap");
    let imap_port = imap_listener.local_addr().expect("addr").port();
    let imap_acceptor = acceptor.clone();
    let imap_srv = tokio::spawn(async move {
        let (tcp, _) = imap_listener.accept().await.expect("accept");
        let _ = imap_acceptor.accept(tcp).await;
    });

    let imap_backend = RustlsImapBackend::with_timeout(Duration::from_secs(5));
    let imap_err = imap_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port: imap_port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("untrusted self-signed IMAP cert must fail");
    assert_eq!(
        imap_err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port: imap_port,
            reason: "tls_handshake_failed",
        }
    );
    let _ = imap_srv.await;

    // 2. Implicit TLS SMTP server with untrusted self-signed cert.
    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind smtp");
    let smtp_port = smtp_listener.local_addr().expect("addr").port();
    let smtp_acceptor = acceptor.clone();
    let smtp_srv = tokio::spawn(async move {
        let (tcp, _) = smtp_listener.accept().await.expect("accept");
        let _ = smtp_acceptor.accept(tcp).await;
    });

    let smtp_backend = LettreSmtpBackend::with_timeout(Duration::from_secs(5));
    let smtp_err = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port: smtp_port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("untrusted self-signed SMTP cert must fail");
    assert_eq!(
        smtp_err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port: smtp_port,
            reason: "tls_handshake_failed",
        }
    );
    let _ = smtp_srv.await;

    // 3. RequiredStartTls SMTP server with untrusted self-signed cert.
    let starttls_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind starttls");
    let starttls_port = starttls_listener.local_addr().expect("addr").port();
    let smtp_starttls_acceptor = acceptor.clone();
    let starttls_srv = tokio::spawn(async move {
        let (tcp, _) = starttls_listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 STARTTLS\r\n")
                    .await;
            } else if upper.starts_with("STARTTLS") {
                let _ = reader.get_mut().write_all(b"220 Ready to start TLS\r\n").await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let _ = smtp_starttls_acceptor.accept(raw).await;
                break;
            }
            line.clear();
        }
    });

    let starttls_err = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port: starttls_port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("untrusted self-signed SMTP STARTTLS cert must fail");
    assert_eq!(
        starttls_err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port: starttls_port,
            reason: "tls_handshake_failed",
        }
    );
    let _ = starttls_srv.await;

    // 4. RequiredStartTls IMAP server with untrusted self-signed cert.
    let imap_stls_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind imap stls");
    let imap_stls_port = imap_stls_listener.local_addr().expect("addr").port();
    let imap_stls_srv = tokio::spawn(async move {
        let (tcp, _) = imap_stls_listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\na001 OK\r\n")
                    .await;
            } else if upper.contains("STARTTLS") {
                let _ = reader.get_mut().write_all(b"a002 OK Begin TLS\r\n").await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let _ = acceptor.accept(raw).await;
                break;
            }
            line.clear();
        }
    });

    let imap_stls_err = imap_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port: imap_stls_port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("untrusted self-signed IMAP STARTTLS cert must fail");
    assert_eq!(
        imap_stls_err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port: imap_stls_port,
            reason: "tls_handshake_failed",
        }
    );
    let _ = imap_stls_srv.await;
}

#[tokio::test]
async fn imap_post_tls_paths_cover_implicit_starttls_greeting_logindisabled_and_auth_rejected() {
    let acceptor = test_tls_acceptor();
    let backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_secs(5),
        test_trusted_client_config(),
    );

    // 1. ImplicitTls happy path
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_imap_post_tls(tls, Some("* OK ready\r\n"), "IMAP4rev1 AUTH=PLAIN", true, cap)
            .await;
    });
    backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("implicit tls login ok");
    let _ = srv.await;
    let wire = captured.lock().await;
    assert!(wire.contains("CAPABILITY"));
    assert!(wire.contains("LOGIN"));
    assert!(wire.contains("LOGOUT"));

    // 2. ImplicitTls * BYE greeting rejected without sending LOGIN
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_imap_post_tls(tls, Some("* BYE server busy\r\n"), "IMAP4rev1", true, cap).await;
    });
    let bye_err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("BYE greeting must be rejected");
    assert_eq!(
        bye_err,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "imap_greeting_rejected",
        }
    );
    let _ = srv.await;
    assert!(!captured.lock().await.contains("LOGIN"));

    // 3. RequiredStartTls happy path with fresh post-TLS CAPABILITY
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\na001 OK\r\n")
                    .await;
            } else if upper.contains("STARTTLS") {
                let _ = reader.get_mut().write_all(b"a002 OK Begin TLS\r\n").await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let tls = acc.accept(raw).await.expect("tls accept");
                drive_mock_imap_post_tls(tls, None, "IMAP4rev1 AUTH=PLAIN", true, cap).await;
                break;
            }
            line.clear();
        }
    });
    backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("starttls login ok");
    let _ = srv.await;
    let wire = captured.lock().await;
    assert!(wire.contains("CAPABILITY"));
    assert!(wire.contains("LOGIN"));

    // 4. Post-TLS LOGINDISABLED aborts before sending LOGIN
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_imap_post_tls(
            tls,
            Some("* OK ready\r\n"),
            "IMAP4rev1 LOGINDISABLED",
            true,
            cap,
        )
        .await;
    });
    let disabled_err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("LOGINDISABLED must abort");
    assert_eq!(
        disabled_err,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "imap_login_disabled",
        }
    );
    let _ = srv.await;
    assert!(!captured.lock().await.contains("LOGIN"));

    // 5. Post-TLS LOGIN NO -> AuthRejected
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_imap_post_tls(tls, Some("* OK ready\r\n"), "IMAP4rev1", false, cap).await;
    });
    let auth_err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("wrong-pass"),
        })
        .await
        .expect_err("LOGIN NO must map to AuthRejected");
    assert_eq!(
        auth_err,
        CoreError::AuthRejected {
            host: String::from("localhost"),
            port,
        }
    );
    let _ = srv.await;

    // 6. ImplicitTls * PREAUTH greeting rejected without sending LOGIN
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let acc = acceptor.clone();
    let cap = Arc::clone(&captured);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_imap_post_tls(
            tls,
            Some("* PREAUTH already logged in\r\n"),
            "IMAP4rev1",
            true,
            cap,
        )
        .await;
    });
    let preauth_err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("PREAUTH greeting must be rejected");
    assert_eq!(
        preauth_err,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "imap_greeting_rejected",
        }
    );
    let _ = srv.await;
    assert!(!captured.lock().await.contains("LOGIN"));

    // 7. Hanging LOGOUT after successful LOGIN still returns Ok(()) before overall timeout
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let saw_logout = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_logout_srv = Arc::clone(&saw_logout);
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let _ = reader.get_mut().flush().await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let mut parts = line.split_whitespace();
            let tag = parts.next().unwrap_or("a001").to_owned();
            let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
            match cmd.as_str() {
                "CAPABILITY" => {
                    let resp = format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n");
                    let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    let _ = reader.get_mut().flush().await;
                }
                "LOGIN" => {
                    let resp = format!("{tag} OK logged in\r\n");
                    let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    let _ = reader.get_mut().flush().await;
                }
                "LOGOUT" => {
                    saw_logout_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    break;
                }
                _ => break,
            }
            line.clear();
        }
    });
    let fast_backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_millis(600),
        test_trusted_client_config(),
    );
    fast_backend
        .verify_connection(&ConnectionParams {
            host: String::from("127.0.0.1"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("hanging LOGOUT must not fail verified IMAP login");
    assert!(
        saw_logout.load(std::sync::atomic::Ordering::SeqCst),
        "mock server should have received LOGOUT before bounded timeout elapsed"
    );
    srv.abort();
}

#[tokio::test]
async fn imap_pre_tls_bounds_and_malformed_ok_tokens_are_rejected() {
    let backend = RustlsImapBackend::with_timeout(Duration::from_secs(5));

    // 1. Malformed greeting "* OKAY" rejected
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.expect("accept");
        let _ = tcp.write_all(b"* OKAY invalid token\r\n").await;
    });
    let err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("malformed * OKAY greeting must fail");
    assert_eq!(
        err,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "imap_greeting_rejected",
        }
    );
    let _ = srv.await;

    // 2. Malformed "a002 OKAY" rejected
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.contains("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\na001 OK\r\n")
                    .await;
            } else if upper.contains("STARTTLS") {
                let _ = reader.get_mut().write_all(b"a002 OKAY not ok\r\n").await;
                break;
            }
            line.clear();
        }
    });
    let err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("malformed a002 OKAY must fail");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "starttls_unavailable",
        }
    );
    let _ = srv.await;

    // 3. Oversized pre-TLS line (> 8192 bytes without LF) -> imap_line_too_long
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.expect("accept");
        let huge = vec![b'A'; 9000];
        let _ = tcp.write_all(&huge).await;
        let _ = tcp.flush().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    });
    let err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("oversized pre-TLS line must fail");
    assert_eq!(
        err,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "imap_line_too_long",
        }
    );
    let _ = srv.await;

    // 4. Unbounded untagged pre-TLS flood (> 64 lines) -> starttls_unavailable
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            for _ in 0..70 {
                if reader.get_mut().write_all(b"* OK spam\r\n").await.is_err() {
                    break;
                }
            }
        }
    });
    let err = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("unbounded pre-TLS line flood must fail");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "starttls_unavailable",
        }
    );
    let _ = srv.await;
}

#[tokio::test]
async fn rustls_imap_sync_session_exercises_list_select_search_fetch_idle_and_logout() {
    use tokio::sync::Notify;

    use crate::net::IdleOutcome;
    use crate::sync::folders::SpecialUse;

    let acceptor = test_tls_acceptor();
    let backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_secs(5),
        test_trusted_client_config(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let _ = reader.get_mut().flush().await;

        let hdr_payload = b"From: a@example.test\r\nSubject: Hi\r\n\r\n";
        let full_payload = b"From: a@example.test\r\nSubject: Hi\r\n\r\nHello body\r\n";

        let mut line = String::new();
        let mut idle_tag: Option<String> = None;
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(tag) = idle_tag.take() {
                if trimmed.eq_ignore_ascii_case("DONE") {
                    let _ = reader
                        .get_mut()
                        .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                        .await;
                    let _ = reader.get_mut().flush().await;
                }
                line.clear();
                continue;
            }
            let mut parts = trimmed.splitn(2, ' ');
            let tag = parts.next().unwrap_or("t").to_owned();
            let cmd = parts.next().unwrap_or("");
            let upper = cmd.to_ascii_uppercase();

            if upper.starts_with("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* CAPABILITY IMAP4rev1 IDLE SPECIAL-USE\r\n{tag} OK CAPABILITY\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("LOGIN ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("LIST ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* LIST (\\HasNoChildren) \"/\" \"inbox\"\r\n\
                             * LIST (\\Sent) \"/\" \"Sent Items\"\r\n\
                             * LIST (\\Noselect) \"/\" \"[Gmail]\"\r\n\
                             {tag} OK LIST\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("EXAMINE ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* 2 EXISTS\r\n\
                             * OK [UIDVALIDITY 4242]\r\n\
                             {tag} OK [READ-ONLY] EXAMINE\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("UID SEARCH SINCE ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 11\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID SEARCH ALL") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 10 11\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[HEADER]") {
                // Prepend an unsolicited flag-only FETCH and an unrequested UID to verify filtering.
                let unsolicited = b"* 99 FETCH (UID 10 FLAGS (\\Seen))\r\n* 98 FETCH (UID 999 FLAGS () BODY[HEADER] {12}\r\nSubject: X\r\n)\r\n";
                let _ = reader.get_mut().write_all(unsolicited).await;
                let resp = format!(
                    "* 1 FETCH (UID 10 FLAGS (\\Seen \\Flagged) RFC822.SIZE 120 BODY[HEADER] {{{}}}\r\n",
                    hdr_payload.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                let _ = reader.get_mut().write_all(hdr_payload).await;
                let _ = reader
                    .get_mut()
                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                let unsolicited = b"* 99 FETCH (UID 11 FLAGS (\\Seen))\r\n* 98 FETCH (UID 999 FLAGS () BODY[] {12}\r\nSubject: X\r\n)\r\n";
                let _ = reader.get_mut().write_all(unsolicited).await;
                let resp = format!(
                    "* 2 FETCH (UID 11 FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n",
                    full_payload.len(),
                    full_payload.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                let _ = reader.get_mut().write_all(full_payload).await;
                let _ = reader
                    .get_mut()
                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                    .await;
            } else if upper == "IDLE" {
                idle_tag = Some(tag);
                let _ = reader
                    .get_mut()
                    .write_all(b"+ idling\r\n* 3 EXISTS\r\n")
                    .await;
            } else if upper == "LOGOUT" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let mut session = backend
        .open_sync_session(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect("open sync session");
    assert!(session.supports_idle());

    let mailboxes = session.list_mailboxes().await.expect("list mailboxes");
    assert!(mailboxes.iter().any(|m| m.name == "INBOX" && m.selectable));
    assert!(
        mailboxes
            .iter()
            .any(|m| m.name == "Sent Items" && m.special_use == Some(SpecialUse::Sent))
    );
    assert!(mailboxes.iter().any(|m| m.name == "[Gmail]" && !m.selectable));

    let sel = session.select_mailbox("INBOX").await.expect("select INBOX");
    assert_eq!(sel.uidvalidity, 4242);
    assert_eq!(sel.exists, 2);

    assert_eq!(
        session.uid_search_since("01-Jan-2026").await.expect("since"),
        vec![11]
    );
    assert_eq!(
        session.uid_search_all().await.expect("all"),
        vec![10, 11]
    );

    let headers = session.uid_fetch_headers(&[10]).await.expect("fetch headers");
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].uid, 10);
    assert!(!headers[0].is_unread);
    assert!(headers[0].is_starred);
    assert_eq!(headers[0].size_bytes, 120);
    assert!(headers[0].header_bytes.starts_with(b"From: a@example.test"));

    let full = session.uid_fetch_rfc822(&[11]).await.expect("fetch rfc822");
    assert_eq!(full.len(), 1);
    assert_eq!(full[0].uid, 11);
    assert!(full[0].is_unread);
    assert!(!full[0].is_starred);
    assert!(full[0].rfc822_bytes.ends_with(b"Hello body\r\n"));

    let outcome = session
        .idle_until(Duration::from_secs(5), Arc::new(Notify::new()))
        .await
        .expect("idle_until");
    assert_eq!(outcome, IdleOutcome::MailboxChanged);

    session.logout().await.expect("logout");
    let _ = srv.await;
}

#[tokio::test]
async fn rustls_imap_sync_session_idle_cycle_elapsed_and_interrupted_preserve_session() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

    use crate::net::IdleOutcome;

    let acceptor = test_tls_acceptor();
    let backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_secs(5),
        test_trusted_client_config(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let mut reader = BufReader::new(tls);
        let _ = reader
            .get_mut()
            .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] quiet mock ready\r\n")
            .await;
        let _ = reader.get_mut().flush().await;

        let mut idle_tag: Option<String> = None;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(tag) = idle_tag.take()
                && trimmed.eq_ignore_ascii_case("DONE")
            {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                line.clear();
                continue;
            }
            let mut parts = trimmed.splitn(2, ' ');
            let tag = parts.next().unwrap_or("").to_owned();
            let rest = parts.next().unwrap_or("");
            let upper = rest.to_ascii_uppercase();
            if upper.starts_with("LOGIN ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                    .await;
            } else if upper == "CAPABILITY" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("EXAMINE ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 77]\r\n{tag} OK [READ-ONLY] EXAMINE\r\n")
                            .as_bytes(),
                    )
                    .await;
            } else if upper == "IDLE" {
                // Stay silent until client sends DONE.
                idle_tag = Some(tag);
                let _ = reader.get_mut().write_all(b"+ idling\r\n").await;
            } else if upper == "UID SEARCH ALL" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 42\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper == "LOGOUT" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let mut session = backend
        .open_sync_session(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect("open sync session");
    let _ = session.select_mailbox("INBOX").await.expect("select");

    // 1. CycleElapsed: quiet server, short max_duration.
    let elapsed = session
        .idle_until(Duration::from_millis(40), Arc::new(Notify::new()))
        .await
        .expect("idle CycleElapsed");
    assert_eq!(elapsed, IdleOutcome::CycleElapsed);

    // 2. Interrupted: notify fires while idling quietly.
    let notify = Arc::new(Notify::new());
    let notify_fire = Arc::clone(&notify);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        notify_fire.notify_one();
    });
    let interrupted = session
        .idle_until(Duration::from_secs(5), notify)
        .await
        .expect("idle Interrupted");
    assert_eq!(interrupted, IdleOutcome::Interrupted);

    // 3. Stream remains synchronized for subsequent commands and LOGOUT.
    assert_eq!(
        session.uid_search_all().await.expect("post-idle search"),
        vec![42]
    );
    session.logout().await.expect("logout");
    let _ = srv.await;
}
