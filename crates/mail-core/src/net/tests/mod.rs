mod imap_tests;
mod smtp_tests;

use std::sync::Arc;

use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;

// Self-signed ECDSA P-256 certificate for `localhost` / `127.0.0.1` (not in Windows root store).
const TEST_SELF_SIGNED_CERT_DER: &[u8] = &[
    48, 130, 1, 62, 48, 129, 229, 160, 3, 2, 1, 2, 2, 9, 0, 191, 250, 69, 28, 157, 228, 167, 92,
    48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 48, 20, 49, 18, 48, 16, 6, 3, 85, 4, 3, 19, 9,
    108, 111, 99, 97, 108, 104, 111, 115, 116, 48, 32, 23, 13, 50, 54, 49, 49, 51, 48, 48, 50, 52,
    53, 53, 53, 90, 24, 15, 50, 48, 55, 54, 49, 50, 48, 49, 48, 50, 52, 53, 53, 53, 90, 48, 20, 49,
    18, 48, 16, 6, 3, 85, 4, 3, 19, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116, 48, 89, 48, 19,
    6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206, 61, 3, 1, 7, 3, 66, 0, 4, 246, 223,
    22, 158, 120, 255, 160, 58, 247, 146, 211, 19, 255, 244, 12, 24, 8, 110, 8, 55, 191, 22, 52,
    226, 170, 179, 226, 145, 207, 161, 228, 31, 204, 8, 69, 71, 13, 78, 208, 98, 132, 116, 145,
    158, 156, 189, 8, 231, 135, 121, 50, 182, 71, 198, 177, 71, 77, 207, 31, 101, 218, 52, 238, 8,
    163, 30, 48, 28, 48, 26, 6, 3, 85, 29, 17, 4, 19, 48, 17, 130, 9, 108, 111, 99, 97, 108, 104,
    111, 115, 116, 135, 4, 127, 0, 0, 1, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 3, 72, 0, 48,
    69, 2, 33, 0, 253, 171, 238, 150, 142, 149, 143, 176, 49, 168, 246, 73, 61, 89, 116, 41, 182,
    102, 233, 198, 42, 6, 203, 215, 199, 160, 167, 213, 204, 59, 143, 240, 2, 32, 20, 221, 131,
    137, 190, 254, 188, 19, 39, 188, 78, 172, 6, 137, 186, 57, 99, 96, 67, 244, 76, 8, 142, 129,
    43, 31, 113, 240, 149, 68, 120, 220,
];

const TEST_SELF_SIGNED_KEY_PKCS8_DER: &[u8] = &[
    48, 129, 162, 2, 1, 0, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206, 61, 3,
    1, 7, 4, 121, 48, 119, 2, 1, 1, 4, 32, 141, 110, 102, 52, 33, 251, 134, 40, 253, 65, 217, 5,
    150, 216, 20, 126, 68, 238, 111, 149, 216, 183, 137, 209, 176, 83, 64, 211, 219, 89, 139, 255,
    160, 10, 6, 8, 42, 134, 72, 206, 61, 3, 1, 7, 161, 68, 3, 66, 0, 4, 246, 223, 22, 158, 120,
    255, 160, 58, 247, 146, 211, 19, 255, 244, 12, 24, 8, 110, 8, 55, 191, 22, 52, 226, 170, 179,
    226, 145, 207, 161, 228, 31, 204, 8, 69, 71, 13, 78, 208, 98, 132, 116, 145, 158, 156, 189, 8,
    231, 135, 121, 50, 182, 71, 198, 177, 71, 77, 207, 31, 101, 218, 52, 238, 8, 160, 13, 48, 11,
    6, 3, 85, 29, 15, 49, 4, 3, 2, 0, 128,
];

fn test_tls_acceptor() -> TlsAcceptor {
    // deny.toml bans aws-lc-rs to keep static-CRT Windows builds toolchain-free.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = CertificateDer::from(TEST_SELF_SIGNED_CERT_DER.to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        TEST_SELF_SIGNED_KEY_PKCS8_DER.to_vec(),
    ));
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("server versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("server cert");
    TlsAcceptor::from(Arc::new(server_cfg))
}

fn test_trusted_client_config() -> Arc<rustls::ClientConfig> {
    // deny.toml bans aws-lc-rs to keep static-CRT Windows builds toolchain-free.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(TEST_SELF_SIGNED_CERT_DER.to_vec()))
        .expect("add test root cert");
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(cfg)
}

async fn drive_mock_imap_post_tls<S>(
    stream: S,
    send_greeting: Option<&'static str>,
    post_tls_caps: &'static str,
    accept_login: bool,
    captured: Arc<Mutex<String>>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(stream);
    if let Some(greeting) = send_greeting {
        let _ = reader.get_mut().write_all(greeting.as_bytes()).await;
        let _ = reader.get_mut().flush().await;
    }
    let mut line = String::new();
    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
        captured.lock().await.push_str(&line);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_ascii_whitespace();
        let tag = parts.next().unwrap_or("a");
        let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
        match cmd.as_str() {
            "CAPABILITY" => {
                let resp =
                    format!("* CAPABILITY {post_tls_caps}\r\n{tag} OK CAPABILITY completed\r\n");
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
            }
            "LOGIN" => {
                let resp = if accept_login {
                    format!("{tag} OK LOGIN completed\r\n")
                } else {
                    format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                };
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
            }
            "LOGOUT" => {
                let resp = format!("* BYE Logging out\r\n{tag} OK LOGOUT completed\r\n");
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            _ => {
                let resp = format!("{tag} BAD unknown\r\n");
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
            }
        }
        let _ = reader.get_mut().flush().await;
        line.clear();
    }
}

async fn drive_mock_smtp_post_tls<S>(stream: S, send_greeting: bool, auth_response: &'static str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(stream);
    if send_greeting {
        let _ = reader.get_mut().write_all(b"220 localhost ESMTP\r\n").await;
        let _ = reader.get_mut().flush().await;
    }
    let mut line = String::new();
    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
        let upper = line.trim_end_matches(['\r', '\n']).to_ascii_uppercase();
        if upper.starts_with("EHLO") {
            let _ = reader
                .get_mut()
                .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                .await;
        } else if upper.starts_with("AUTH ") {
            let _ = reader.get_mut().write_all(auth_response.as_bytes()).await;
        } else if upper.starts_with("NOOP") {
            let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
        } else if upper.starts_with("QUIT") {
            let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
            let _ = reader.get_mut().flush().await;
            break;
        }
        let _ = reader.get_mut().flush().await;
        line.clear();
    }
}
