use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use super::{TEST_SELF_SIGNED_CERT_DER, drive_mock_smtp_post_tls, test_tls_acceptor};
use crate::credentials::SecretString;
use crate::domain::{AccountId, TlsMode};
use crate::error::CoreError;
use crate::net::{
    ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend,
    SmtpSendRequest,
};

#[tokio::test]
async fn smtp_starttls_downgrade_pipelined_and_454_rejection_abort_cleanly() {
    let smtp_backend = LettreSmtpBackend::with_timeout(Duration::from_secs(5));

    // 1. Missing STARTTLS capability
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        let _ = reader.get_mut().write_all(b"220 mock.smtp ESMTP\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            captured_srv.lock().await.push_str(&line);
            if line.to_ascii_uppercase().starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-mock.smtp\r\n250 AUTH PLAIN LOGIN\r\n")
                    .await;
            } else if line.to_ascii_uppercase().starts_with("QUIT") {
                let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                break;
            }
            line.clear();
        }
    });

    let err = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("super-secret-password"),
        })
        .await
        .expect_err("SMTP without STARTTLS must abort");
    assert_eq!(
        err,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "starttls_unavailable",
        }
    );

    let _ = server.await;
    let wire = captured.lock().await;
    assert!(!wire.contains("AUTH"));
    assert!(!wire.contains("super-secret-password"));

    // 2. STARTTLS returns 454 temporary TLS failure -> TlsError(starttls_unavailable)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        let _ = reader.get_mut().write_all(b"220 mock.smtp ESMTP\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-mock.smtp\r\n250 STARTTLS\r\n")
                    .await;
            } else if upper.starts_with("STARTTLS") {
                let _ = reader
                    .get_mut()
                    .write_all(b"454 TLS not available due to temporary reason\r\n")
                    .await;
            } else if upper.starts_with("QUIT") {
                let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                break;
            }
            line.clear();
        }
    });

    let err_454 = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("super-secret-password"),
        })
        .await
        .expect_err("454 STARTTLS rejection must map to TlsError");
    assert_eq!(
        err_454,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "starttls_unavailable",
        }
    );
    let _ = server.await;

    // 3. Pipelined bytes after 220 Ready to start TLS -> TlsError(pre_starttls_pipelined_data)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        let _ = reader.get_mut().write_all(b"220 mock.smtp ESMTP\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-mock.smtp\r\n250 STARTTLS\r\n")
                    .await;
            } else if upper.starts_with("STARTTLS") {
                let _ = reader
                    .get_mut()
                    .write_all(b"220 Ready to start TLS\r\n250 injected\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            line.clear();
        }
    });

    let err_pipe = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("super-secret-password"),
        })
        .await
        .expect_err("pipelined SMTP bytes after STARTTLS must fail");
    assert_eq!(
        err_pipe,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "pre_starttls_pipelined_data",
        }
    );
    let _ = server.await;
}

#[tokio::test]
async fn smtp_post_tls_paths_cover_implicit_starttls_ok_and_535_auth_rejected() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    // 1. ImplicitTls happy path (AUTH + NOOP -> Ok)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_post_tls(tls, true, "235 Authentication successful\r\n").await;
    });
    backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("implicit tls smtp ok");
    let _ = srv.await;

    // 2. RequiredStartTls happy path (STARTTLS -> TLS -> EHLO -> AUTH -> NOOP -> Ok)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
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
                let _ = reader
                    .get_mut()
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let tls = acc.accept(raw).await.expect("tls accept");
                drive_mock_smtp_post_tls(tls, false, "235 Authentication successful\r\n").await;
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
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("starttls smtp ok");
    let _ = srv.await;

    // 3. Post-TLS 535 -> AuthRejected
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_post_tls(
            tls,
            true,
            "535 5.7.8 Authentication credentials invalid\r\n",
        )
        .await;
    });
    let err_535 = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("wrong-pass"),
        })
        .await
        .expect_err("535 must map to AuthRejected");
    assert_eq!(
        err_535,
        CoreError::AuthRejected {
            host: String::from("localhost"),
            port,
        }
    );
    let _ = srv.await;

    // 4. 538 Encryption required maps to TlsError(starttls_unavailable), not AuthRejected
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_post_tls(tls, true, "538 Encryption required for auth\r\n").await;
    });
    let err_538 = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("538 must map to TlsError");
    assert_eq!(
        err_538,
        CoreError::TlsError {
            host: String::from("localhost"),
            port,
            reason: "starttls_unavailable",
        }
    );
    let _ = srv.await;

    // 5. ImplicitTls 454 temporary auth failure is ConnectionFailed, not starttls_unavailable
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_post_tls(tls, true, "454 4.7.0 Temporary authentication failure\r\n").await;
    });
    let err_454_implicit = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("ImplicitTls 454 must not map to starttls_unavailable");
    assert_eq!(
        err_454_implicit,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "smtp_connection_failed",
        }
    );
    let _ = srv.await;

    // 6. ImplicitTls 530 auth required maps to AuthRejected, not starttls_unavailable
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_post_tls(tls, true, "530 5.7.0 Authentication required\r\n").await;
    });
    let err_530_implicit = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("ImplicitTls 530 must map to AuthRejected");
    assert_eq!(
        err_530_implicit,
        CoreError::AuthRejected {
            host: String::from("localhost"),
            port,
        }
    );
    let _ = srv.await;
}

#[tokio::test]
async fn smtp_starttls_post_tls_530_and_454_map_to_auth_and_connection_errors() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    // 1. RequiredStartTls post-TLS 530 maps to AuthRejected (not starttls_unavailable)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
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
                let _ = reader
                    .get_mut()
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let tls = acc.accept(raw).await.expect("tls accept");
                drive_mock_smtp_post_tls(tls, false, "530 5.7.0 Authentication required\r\n").await;
                break;
            }
            line.clear();
        }
    });
    let err_530 = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("post-TLS STARTTLS 530 must map to AuthRejected");
    assert_eq!(
        err_530,
        CoreError::AuthRejected {
            host: String::from("localhost"),
            port,
        }
    );
    let _ = srv.await;

    // 2. RequiredStartTls post-TLS 454 maps to ConnectionFailed(smtp_connection_failed)
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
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
                let _ = reader
                    .get_mut()
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let tls = acceptor.accept(raw).await.expect("tls accept");
                drive_mock_smtp_post_tls(
                    tls,
                    false,
                    "454 4.7.0 Temporary authentication failure\r\n",
                )
                .await;
                break;
            }
            line.clear();
        }
    });
    let err_454 = backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect_err("post-TLS STARTTLS 454 must map to smtp_connection_failed");
    assert_eq!(
        err_454,
        CoreError::ConnectionFailed {
            host: String::from("localhost"),
            port,
            reason: "smtp_connection_failed",
        }
    );
    let _ = srv.await;
}

#[tokio::test]
async fn smtp_slow_quit_after_noop_ok_still_succeeds_without_timeout() {
    let acceptor = test_tls_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let saw_quit = Arc::new(AtomicBool::new(false));
    let saw_quit_srv = Arc::clone(&saw_quit);

    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
        let _ = reader.get_mut().flush().await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.trim_end_matches(['\r', '\n']).to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                    .await;
            } else if upper.starts_with("AUTH ") {
                let _ = reader
                    .get_mut()
                    .write_all(b"235 Authentication successful\r\n")
                    .await;
            } else if upper.starts_with("NOOP") {
                let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
            } else if upper.starts_with("QUIT") {
                saw_quit_srv.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(10)).await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    // Use a 3s verify budget (covering Windows ::1 -> 127.0.0.1 loopback fallback) while
    // the server stalls QUIT for 10s (far exceeding both verify and bounded QUIT timeouts).
    let fast_backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(3),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );
    let started = std::time::Instant::now();
    fast_backend
        .verify_connection(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
        })
        .await
        .expect("stalled QUIT after NOOP 250 OK must not fail verified SMTP connection");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "bounded QUIT teardown must not wait for the 10s server stall"
    );
    assert!(
        saw_quit.load(Ordering::SeqCst),
        "mock server should have received QUIT before bounded timeout elapsed"
    );
    srv.abort();
}

#[tokio::test]
async fn imap_and_smtp_verification_enforce_timeout_on_stalled_server() {
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind imap");
    let imap_port = imap_listener.local_addr().expect("addr").port();
    let imap_accepted = Arc::new(AtomicBool::new(false));
    let imap_accepted_srv = Arc::clone(&imap_accepted);
    let imap_srv = tokio::spawn(async move {
        let (_tcp, _) = imap_listener.accept().await.expect("accept");
        imap_accepted_srv.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let imap_backend = RustlsImapBackend::with_timeout(Duration::from_millis(120));
    let imap_err = imap_backend
        .verify_connection(&ConnectionParams {
            host: String::from("127.0.0.1"),
            port: imap_port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("stalled IMAP server must time out");
    assert!(imap_accepted.load(Ordering::SeqCst));
    assert_eq!(
        imap_err,
        CoreError::ConnectionFailed {
            host: String::from("127.0.0.1"),
            port: imap_port,
            reason: "timeout",
        }
    );
    imap_srv.abort();

    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind smtp");
    let smtp_port = smtp_listener.local_addr().expect("addr").port();
    let smtp_accepted = Arc::new(AtomicBool::new(false));
    let smtp_accepted_srv = Arc::clone(&smtp_accepted);
    let smtp_srv = tokio::spawn(async move {
        let (_tcp, _) = smtp_listener.accept().await.expect("accept");
        smtp_accepted_srv.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let smtp_backend = LettreSmtpBackend::with_timeout(Duration::from_millis(120));
    let smtp_err = smtp_backend
        .verify_connection(&ConnectionParams {
            host: String::from("127.0.0.1"),
            port: smtp_port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret"),
        })
        .await
        .expect_err("stalled SMTP server must time out");
    assert!(smtp_accepted.load(Ordering::SeqCst));
    assert_eq!(
        smtp_err,
        CoreError::ConnectionFailed {
            host: String::from("127.0.0.1"),
            port: smtp_port,
            reason: "timeout",
        }
    );
    smtp_srv.abort();
}

async fn drive_mock_smtp_send<S>(
    stream: S,
    captured: Arc<Mutex<Vec<String>>>,
    send_greeting: bool,
    auth_response: &'static str,
    rcpt_response: &'static str,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(stream);
    if send_greeting {
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
    }
    let mut line = String::new();
    let mut in_data = false;
    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        let upper = trimmed.to_ascii_uppercase();
        captured.lock().await.push(trimmed.clone());
        if in_data {
            if trimmed == "." {
                let _ = reader
                    .get_mut()
                    .write_all(b"250 2.0.0 Ok: queued as m41l\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
        } else if upper.starts_with("EHLO") {
            let _ = reader
                .get_mut()
                .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                .await;
        } else if upper.starts_with("AUTH ") {
            let _ = reader.get_mut().write_all(auth_response.as_bytes()).await;
        } else if upper.starts_with("MAIL FROM") {
            let _ = reader.get_mut().write_all(b"250 2.1.0 Ok\r\n").await;
        } else if upper.starts_with("RCPT TO") {
            let _ = reader.get_mut().write_all(rcpt_response.as_bytes()).await;
        } else if upper.starts_with("DATA") {
            let _ = reader
                .get_mut()
                .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await;
            in_data = true;
        } else if upper.starts_with("QUIT") {
            let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
            let _ = reader.get_mut().flush().await;
            break;
        } else if upper.starts_with("RSET") {
            let _ = reader.get_mut().write_all(b"250 Ok\r\n").await;
        }
        let _ = reader.get_mut().flush().await;
        line.clear();
    }
}

async fn send_with_smtp_password(
    backend: &LettreSmtpBackend,
    account_id: &AccountId,
    port: u16,
    password: &str,
) {
    backend
        .send_raw(SmtpSendRequest {
            account_id: account_id.clone(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new(password.to_owned()),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: x\r\n\r\nx\r\n".to_vec(),
        })
        .await
        .expect("send raw");
}

#[tokio::test]
async fn smtp_drop_account_rebuilds_the_pooled_transport_with_new_credentials() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.expect("accept");
            let tls = acc.accept(tcp).await.expect("tls accept");
            let captured = Arc::clone(&captured_srv);
            handlers.push(tokio::spawn(async move {
                drive_mock_smtp_send(
                    tls,
                    captured,
                    true,
                    "235 Authentication successful\r\n",
                    "250 2.1.5 Ok\r\n",
                )
                .await;
            }));
        }
        for handler in handlers {
            let _ = handler.await;
        }
    });

    let account_id = AccountId::new_v7();
    send_with_smtp_password(&backend, &account_id, port, "old-pass").await;
    backend.drop_account(&account_id);
    send_with_smtp_password(&backend, &account_id, port, "new-pass").await;
    drop(backend);
    srv.abort();
    let _ = srv.await;

    let lines = captured.lock().await;
    let auths: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("AUTH PLAIN "))
        .collect();
    assert_eq!(
        auths.len(),
        2,
        "drop_account must force a fresh authenticated connection: {lines:?}"
    );
    assert_eq!(
        auths[0],
        "AUTH PLAIN AGFsaWNlQGV4YW1wbGUudGVzdABvbGQtcGFzcw=="
    );
    assert_eq!(
        auths[1],
        "AUTH PLAIN AGFsaWNlQGV4YW1wbGUudGVzdABuZXctcGFzcw=="
    );
}

#[tokio::test]
async fn smtp_send_raw_uses_the_explicit_envelope_and_maps_550_to_a_permanent_failure() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_send(
            tls,
            captured_srv,
            true,
            "235 Authentication successful\r\n",
            "250 2.1.5 Ok\r\n",
        )
        .await;
    });

    let eml = b"From: Me <me@example.test>\r\nTo: to@example.test\r\nSubject: Sent subject\r\nMessage-ID: <sent@example.test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody\r\n".to_vec();
    backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![
                String::from("to@example.test"),
                String::from("bcc@example.test"),
            ],
            eml,
        })
        .await
        .expect("send raw");
    let _ = srv.await;

    {
        let lines = captured.lock().await;
        let auth = lines
            .iter()
            .find(|line| line.starts_with("AUTH PLAIN "))
            .expect("AUTH PLAIN line");
        assert_eq!(
            auth, "AUTH PLAIN AGFsaWNlQGV4YW1wbGUudGVzdABzZWNyZXQtcGFzcw==",
            "the pool must authenticate with the request credentials"
        );
    }
    let wire = captured.lock().await.join("\r\n").to_ascii_uppercase();
    assert!(wire.contains("MAIL FROM:<BOUNCE@EXAMPLE.TEST>"), "{wire}");
    assert!(wire.contains("RCPT TO:<TO@EXAMPLE.TEST>"), "{wire}");
    assert!(wire.contains("RCPT TO:<BCC@EXAMPLE.TEST>"), "{wire}");
    assert!(wire.contains("SUBJECT: SENT SUBJECT"), "{wire}");
    assert!(!wire.contains("SECRET-PASS"));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let reject_backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_send(
            tls,
            Arc::new(Mutex::new(Vec::new())),
            true,
            "235 Authentication successful\r\n",
            "550 5.1.1 No such user\r\n",
        )
        .await;
    });
    let failure = reject_backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: x\r\n\r\nx\r\n".to_vec(),
        })
        .await
        .expect_err("550 must fail");
    let _ = srv.await;
    assert_eq!(failure.code, Some(550));
    assert_eq!(failure.class, "smtp_permanent_rejected");
    assert!(!failure.delivery_unknown);
}

#[tokio::test]
async fn smtp_send_raw_over_starttls_upgrades_and_delivers() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(tcp);
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let upper = line.trim_end_matches(['\r', '\n']).to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 STARTTLS\r\n")
                    .await;
            } else if upper.starts_with("STARTTLS") {
                let _ = reader
                    .get_mut()
                    .write_all(b"220 Ready to start TLS\r\n")
                    .await;
                let _ = reader.get_mut().flush().await;
                let raw = reader.into_inner();
                let tls = acc.accept(raw).await.expect("tls accept");
                drive_mock_smtp_send(
                    tls,
                    captured_srv,
                    false,
                    "235 Authentication successful\r\n",
                    "250 2.1.5 Ok\r\n",
                )
                .await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::RequiredStartTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: STARTTLS send\r\n\r\nBody\r\n".to_vec(),
        })
        .await
        .expect("STARTTLS send raw");
    let _ = srv.await;

    let wire = captured.lock().await.join("\r\n").to_ascii_uppercase();
    assert!(wire.contains("AUTH "), "{wire}");
    assert!(wire.contains("MAIL FROM:<BOUNCE@EXAMPLE.TEST>"), "{wire}");
    assert!(wire.contains("RCPT TO:<TO@EXAMPLE.TEST>"), "{wire}");
    assert!(wire.contains("SUBJECT: STARTTLS SEND"), "{wire}");
    assert!(!wire.contains("SECRET-PASS"));
}

#[tokio::test]
async fn smtp_send_raw_stalled_server_maps_timeout_with_unknown_delivery() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    )
    .with_test_send_timeout(Duration::from_millis(150));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
        let mut line = String::new();
        let mut in_data = false;
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
            let upper = trimmed.to_ascii_uppercase();
            if in_data {
                if trimmed == "." {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    break;
                }
            } else if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                    .await;
            } else if upper.starts_with("AUTH ") {
                let _ = reader
                    .get_mut()
                    .write_all(b"235 Authentication successful\r\n")
                    .await;
            } else if upper.starts_with("MAIL FROM") {
                let _ = reader.get_mut().write_all(b"250 2.1.0 Ok\r\n").await;
            } else if upper.starts_with("RCPT TO") {
                let _ = reader.get_mut().write_all(b"250 2.1.5 Ok\r\n").await;
            } else if upper.starts_with("DATA") {
                let _ = reader
                    .get_mut()
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await;
                in_data = true;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: stalled\r\n\r\nBody\r\n".to_vec(),
        })
        .await
        .expect_err("stalled server must time out");
    assert_eq!(failure.code, None);
    assert_eq!(failure.class, "smtp_timeout");
    assert!(failure.delivery_unknown);
    srv.abort();
}

#[tokio::test]
async fn smtp_send_raw_maps_451_transient_and_535_auth_rejections() {
    let acceptor = test_tls_acceptor();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_send(
            tls,
            Arc::new(Mutex::new(Vec::new())),
            true,
            "235 Authentication successful\r\n",
            "451 4.3.0 Try again later\r\n",
        )
        .await;
    });
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );
    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: x\r\n\r\nx\r\n".to_vec(),
        })
        .await
        .expect_err("451 must fail");
    let _ = srv.await;
    assert_eq!(failure.code, Some(451));
    assert_eq!(failure.class, "smtp_transient_rejected");
    assert!(!failure.delivery_unknown);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        drive_mock_smtp_send(
            tls,
            Arc::new(Mutex::new(Vec::new())),
            true,
            "535 5.7.8 Authentication credentials invalid\r\n",
            "250 2.1.5 Ok\r\n",
        )
        .await;
    });
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );
    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("wrong-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: x\r\n\r\nx\r\n".to_vec(),
        })
        .await
        .expect_err("535 must fail");
    let _ = srv.await;
    assert_eq!(failure.code, Some(535));
    assert_eq!(failure.class, "smtp_auth_rejected");
    assert!(!failure.delivery_unknown);
}

#[tokio::test]
async fn smtp_send_raw_connection_drop_after_data_is_unknown_delivery() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_test_root_cert(
        Duration::from_secs(5),
        TEST_SELF_SIGNED_CERT_DER.to_vec(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let acc = acceptor.clone();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acc.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader
            .get_mut()
            .write_all(b"220 localhost ESMTP\r\n")
            .await;
        let mut line = String::new();
        let mut in_data = false;
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
            let upper = trimmed.to_ascii_uppercase();
            if in_data {
                if trimmed == "." {
                    break;
                }
            } else if upper.starts_with("EHLO") {
                let _ = reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                    .await;
            } else if upper.starts_with("AUTH ") {
                let _ = reader
                    .get_mut()
                    .write_all(b"235 Authentication successful\r\n")
                    .await;
            } else if upper.starts_with("MAIL FROM") {
                let _ = reader.get_mut().write_all(b"250 2.1.0 Ok\r\n").await;
            } else if upper.starts_with("RCPT TO") {
                let _ = reader.get_mut().write_all(b"250 2.1.5 Ok\r\n").await;
            } else if upper.starts_with("DATA") {
                let _ = reader
                    .get_mut()
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await;
                in_data = true;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: dropped\r\n\r\nBody\r\n"
                .to_vec(),
        })
        .await
        .expect_err("a drop after DATA must fail");
    let _ = srv.await;
    assert_eq!(failure.code, None);
    assert_eq!(failure.class, "smtp_network");
    assert!(failure.delivery_unknown);
}

#[tokio::test]
async fn smtp_send_raw_untrusted_tls_is_not_unknown_delivery() {
    let acceptor = test_tls_acceptor();
    let backend = LettreSmtpBackend::with_timeout(Duration::from_secs(5));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let _ = acceptor.accept(tcp).await;
    });

    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: tls\r\n\r\nBody\r\n"
                .to_vec(),
        })
        .await
        .expect_err("untrusted TLS must fail");
    srv.abort();
    assert_eq!(failure.code, None);
    assert_eq!(failure.class, "smtp_tls");
    assert!(!failure.delivery_unknown);
}

#[tokio::test]
async fn smtp_send_raw_connection_refused_maps_to_retryable_network_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);

    let backend = LettreSmtpBackend::with_timeout(Duration::from_secs(5));
    let failure = backend
        .send_raw(SmtpSendRequest {
            account_id: AccountId::new_v7(),
            host: String::from("127.0.0.1"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice@example.test"),
            password: SecretString::new("secret-pass"),
            envelope_from: String::from("bounce@example.test"),
            recipients: vec![String::from("to@example.test")],
            eml: b"From: a@example.test\r\nTo: to@example.test\r\nSubject: refused\r\n\r\nBody\r\n"
                .to_vec(),
        })
        .await
        .expect_err("a refused connection must fail before DATA");

    assert_eq!(failure.code, None);
    assert_eq!(failure.class, "smtp_network");
    assert!(
        !failure.delivery_unknown,
        "an offline connect failure is retryable, not duplicate-risky"
    );
}
