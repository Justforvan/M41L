//! Mandatory TLS 1.2+ (`ring` + `rustls-platform-verifier`) IMAP and SMTP connection verifiers.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::imap_proto;
use lettre::transport::smtp::authentication::Credentials as SmtpCredentials;
use lettre::transport::smtp::response::{Category, Detail, Severity};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::credentials::SecretString;
use crate::domain::TlsMode;
use crate::error::CoreError;

/// Object-safe boxed future alias for async backend ports.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PRE_TLS_LINE_BYTES: usize = 8192;
const MAX_PRE_TLS_LINES: usize = 64;

/// Connection parameters passed to live IMAP and SMTP verifiers.
#[derive(Debug, Clone)]
pub struct ConnectionParams {
    pub host: String,
    pub port: u16,
    pub tls_mode: TlsMode,
    pub username: String,
    pub password: SecretString,
}

/// Abstract IMAP backend port for live TLS/authentication verification.
pub trait ImapBackend: Send + Sync {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>>;
}

/// Abstract SMTP backend port for live TLS/authentication verification.
pub trait SmtpBackend: Send + Sync {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>>;
}

/// Builds a strict TLS 1.2+ `rustls` client configuration using `ring` and the Windows OS cert store.
pub fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, CoreError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| CoreError::Runtime {
            op: "build_tls_config",
            reason: "tls_versions_unsupported",
        })?
        .with_platform_verifier()
        .map_err(|_| CoreError::Runtime {
            op: "build_tls_config",
            reason: "platform_verifier_init_failed",
        })?
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Live IMAP verifier backed by `tokio-rustls` (`ring` + `rustls-platform-verifier`) and `async-imap`.
#[derive(Debug, Clone)]
pub struct RustlsImapBackend {
    timeout: Duration,
    #[cfg(test)]
    tls_config_override: Option<Arc<rustls::ClientConfig>>,
}

impl Default for RustlsImapBackend {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_VERIFY_TIMEOUT,
            #[cfg(test)]
            tls_config_override: None,
        }
    }
}

impl RustlsImapBackend {
    /// Creates an IMAP verifier with a custom end-to-end timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            #[cfg(test)]
            tls_config_override: None,
        }
    }

    #[cfg(test)]
    fn with_test_tls_config(timeout: Duration, tls_config: Arc<rustls::ClientConfig>) -> Self {
        Self {
            timeout,
            tls_config_override: Some(tls_config),
        }
    }

    fn client_tls_config(&self) -> Result<Arc<rustls::ClientConfig>, CoreError> {
        #[cfg(test)]
        if let Some(cfg) = &self.tls_config_override {
            return Ok(Arc::clone(cfg));
        }
        build_tls_client_config()
    }

    async fn login_inner(
        &self,
        params: &ConnectionParams,
    ) -> Result<async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>, CoreError> {
        let host = params.host.clone();
        let port = params.port;
        let server_name =
            ServerName::try_from(host.clone()).map_err(|_| CoreError::TlsError {
                host: host.clone(),
                port,
                reason: "invalid_sni_host",
            })?;

        let tls_config = self.client_tls_config()?;
        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|_| CoreError::ConnectionFailed {
                host: host.clone(),
                port,
                reason: "tcp_connect_failed",
            })?;

        let (tls_stream, expect_greeting) = match params.tls_mode {
            TlsMode::ImplicitTls => {
                let tls_stream = TlsConnector::from(tls_config)
                    .connect(server_name, tcp)
                    .await
                    .map_err(|_| CoreError::TlsError {
                        host: host.clone(),
                        port,
                        reason: "tls_handshake_failed",
                    })?;
                (tls_stream, true)
            }
            TlsMode::RequiredStartTls => {
                let tcp = negotiate_imap_starttls(tcp, &host, port).await?;
                let tls_stream = TlsConnector::from(tls_config)
                    .connect(server_name, tcp)
                    .await
                    .map_err(|_| CoreError::TlsError {
                        host: host.clone(),
                        port,
                        reason: "tls_handshake_failed",
                    })?;
                (tls_stream, false)
            }
        };

        // Construct a brand-new IMAP client strictly over the encrypted TLS stream.
        let mut client = async_imap::Client::new(tls_stream);

        if expect_greeting {
            match client.read_response().await {
                Ok(Some(greeting)) => match greeting.parsed() {
                    imap_proto::Response::Data {
                        status: imap_proto::Status::Ok,
                        ..
                    } => {}
                    _ => {
                        return Err(CoreError::ConnectionFailed {
                            host,
                            port,
                            reason: "imap_greeting_rejected",
                        });
                    }
                },
                Ok(None) => {
                    return Err(CoreError::ConnectionFailed {
                        host,
                        port,
                        reason: "imap_eof_greeting",
                    });
                }
                Err(_) => {
                    return Err(CoreError::ConnectionFailed {
                        host,
                        port,
                        reason: "imap_greeting_failed",
                    });
                }
            }
        }

        // Always issue a fresh CAPABILITY inside TLS and abort before LOGIN if LOGINDISABLED is advertised.
        query_post_tls_capabilities(&mut client, &host, port).await?;

        let session = match client
            .login(&params.username, params.password.expose_secret())
            .await
        {
            Ok(session) => session,
            Err((err, _client)) => return Err(map_imap_login_error(err, host, port)),
        };

        Ok(session)
    }
}

impl ImapBackend for RustlsImapBackend {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let mut session = tokio::time::timeout(self.timeout, self.login_inner(params))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: params.host.clone(),
                    port: params.port,
                    reason: "timeout",
                })??;
            // Bound best-effort LOGOUT outside the login deadline so a hanging LOGOUT cannot fail a verified login.
            let logout_timeout = Duration::from_secs(2).min(self.timeout / 2);
            let _ = tokio::time::timeout(logout_timeout, session.logout()).await;
            Ok(())
        })
    }
}

async fn query_post_tls_capabilities<S>(
    client: &mut async_imap::Client<S>,
    host: &str,
    port: u16,
) -> Result<(), CoreError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    client
        .get_mut()
        .write_all(b"m001 CAPABILITY\r\n")
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_post_tls_capability_failed",
        })?;
    client
        .get_mut()
        .flush()
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_post_tls_capability_failed",
        })?;

    let mut login_disabled = false;
    let mut got_done_ok = false;

    for _ in 0..MAX_PRE_TLS_LINES {
        let response = match client.read_response().await {
            Ok(Some(res)) => res,
            Ok(None) | Err(_) => {
                return Err(CoreError::ConnectionFailed {
                    host: host.to_owned(),
                    port,
                    reason: "imap_post_tls_capability_failed",
                });
            }
        };

        match response.parsed() {
            imap_proto::Response::Capabilities(caps) => {
                if caps_contain_login_disabled(caps) {
                    login_disabled = true;
                }
            }
            imap_proto::Response::Done {
                tag,
                status,
                outcome,
            } if tag.0.as_str().eq_ignore_ascii_case("m001") => {
                if let Some(imap_proto::ResponseCode::Capabilities(caps)) = &outcome.code
                    && caps_contain_login_disabled(caps)
                {
                    login_disabled = true;
                }
                got_done_ok = *status == imap_proto::Status::Ok;
                break;
            }
            _ => {}
        }
    }

    if !got_done_ok {
        return Err(CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_post_tls_capability_failed",
        });
    }
    if login_disabled {
        return Err(CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_login_disabled",
        });
    }
    Ok(())
}

fn caps_contain_login_disabled(caps: &[imap_proto::Capability<'_>]) -> bool {
    caps.iter().any(|cap| {
        matches!(
            cap,
            imap_proto::Capability::Atom(atom) if atom.eq_ignore_ascii_case("LOGINDISABLED")
        )
    })
}

fn is_status_ok(upper_trimmed: &str, prefix: &str) -> bool {
    upper_trimmed == prefix
        || upper_trimmed
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(' '))
}

async fn negotiate_imap_starttls(
    tcp: TcpStream,
    host: &str,
    port: u16,
) -> Result<TcpStream, CoreError> {
    let mut reader = BufReader::new(tcp);

    let greeting = read_bounded_line(&mut reader, host, port).await?;
    let greeting_upper = greeting.trim_end_matches(['\r', '\n']).to_ascii_uppercase();
    if !is_status_ok(&greeting_upper, "* OK") {
        return Err(CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_greeting_rejected",
        });
    }

    reader
        .get_mut()
        .write_all(b"a001 CAPABILITY\r\n")
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_write_failed",
        })?;
    reader
        .get_mut()
        .flush()
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_write_failed",
        })?;

    let mut has_starttls = false;
    let mut capability_ok = false;
    for _ in 0..MAX_PRE_TLS_LINES {
        let line = read_bounded_line(&mut reader, host, port).await?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("* CAPABILITY ") || upper == "* CAPABILITY" {
            if trimmed
                .split_ascii_whitespace()
                .skip(2)
                .any(|tok| tok.eq_ignore_ascii_case("STARTTLS"))
            {
                has_starttls = true;
            }
        } else if upper.starts_with("A001 ") {
            if is_status_ok(&upper, "A001 OK") {
                capability_ok = true;
                if let Some(bracketed) = extract_capability_code(trimmed)
                    && bracketed
                        .split_ascii_whitespace()
                        .any(|tok| tok.eq_ignore_ascii_case("STARTTLS"))
                {
                    has_starttls = true;
                }
            }
            break;
        }
    }

    if !capability_ok || !has_starttls {
        return Err(CoreError::TlsError {
            host: host.to_owned(),
            port,
            reason: "starttls_unavailable",
        });
    }

    reader
        .get_mut()
        .write_all(b"a002 STARTTLS\r\n")
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_write_failed",
        })?;
    reader
        .get_mut()
        .flush()
        .await
        .map_err(|_| CoreError::ConnectionFailed {
            host: host.to_owned(),
            port,
            reason: "imap_write_failed",
        })?;

    let mut starttls_ok = false;
    for _ in 0..MAX_PRE_TLS_LINES {
        let line = read_bounded_line(&mut reader, host, port).await?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("A002 ") {
            starttls_ok = is_status_ok(&upper, "A002 OK");
            break;
        }
    }

    if !starttls_ok {
        return Err(CoreError::TlsError {
            host: host.to_owned(),
            port,
            reason: "starttls_unavailable",
        });
    }

    // Reject any plaintext bytes pipelined after the STARTTLS OK line (CVE-2011-0411 / STARTTLS injection).
    if !reader.buffer().is_empty() {
        return Err(CoreError::TlsError {
            host: host.to_owned(),
            port,
            reason: "pre_starttls_pipelined_data",
        });
    }

    Ok(reader.into_inner())
}

async fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    host: &str,
    port: u16,
) -> Result<String, CoreError> {
    let mut buf = Vec::with_capacity(128);
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|_| CoreError::ConnectionFailed {
                host: host.to_owned(),
                port,
                reason: "imap_read_failed",
            })?;
        if available.is_empty() {
            return Err(CoreError::ConnectionFailed {
                host: host.to_owned(),
                port,
                reason: "imap_unexpected_eof",
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > MAX_PRE_TLS_LINE_BYTES {
                return Err(CoreError::ConnectionFailed {
                    host: host.to_owned(),
                    port,
                    reason: "imap_line_too_long",
                });
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if total + len > MAX_PRE_TLS_LINE_BYTES {
            return Err(CoreError::ConnectionFailed {
                host: host.to_owned(),
                port,
                reason: "imap_line_too_long",
            });
        }
        buf.extend_from_slice(available);
        total += len;
        reader.consume(len);
    }

    String::from_utf8(buf).map_err(|_| CoreError::ConnectionFailed {
        host: host.to_owned(),
        port,
        reason: "imap_invalid_utf8",
    })
}

fn extract_capability_code(line: &str) -> Option<&str> {
    let start = line.find('[')?;
    let rest = &line[start + 1..];
    let end = rest.find(']')?;
    let code = &rest[..end];
    let bytes = code.as_bytes();
    if bytes
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"CAPABILITY"))
        && (bytes.len() == 10 || bytes[10].is_ascii_whitespace())
    {
        Some(&code[10..])
    } else {
        None
    }
}

fn map_imap_login_error(err: async_imap::error::Error, host: String, port: u16) -> CoreError {
    match err {
        async_imap::error::Error::No(_) => CoreError::AuthRejected { host, port },
        async_imap::error::Error::Validate(_) => CoreError::Validation("Invalid IMAP credentials"),
        async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost => {
            CoreError::ConnectionFailed {
                host,
                port,
                reason: "imap_io_error",
            }
        }
        _ => CoreError::ConnectionFailed {
            host,
            port,
            reason: "imap_protocol_error",
        },
    }
}

/// Live SMTP verifier backed by `lettre` (`ring` + `rustls-platform-verifier`).
#[derive(Debug, Clone)]
pub struct LettreSmtpBackend {
    timeout: Duration,
    #[cfg(test)]
    extra_root_cert_der: Option<Vec<u8>>,
}

impl Default for LettreSmtpBackend {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_VERIFY_TIMEOUT,
            #[cfg(test)]
            extra_root_cert_der: None,
        }
    }
}

impl LettreSmtpBackend {
    /// Creates an SMTP verifier with a custom timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            #[cfg(test)]
            extra_root_cert_der: None,
        }
    }

    #[cfg(test)]
    fn with_test_root_cert(timeout: Duration, cert_der: Vec<u8>) -> Self {
        Self {
            timeout,
            extra_root_cert_der: Some(cert_der),
        }
    }

    async fn verify_inner(&self, params: &ConnectionParams) -> Result<(), CoreError> {
        let host = params.host.clone();
        let port = params.port;

        let builder = self.build_transport(&host, params.tls_mode, port)?;

        let transport = builder
            .port(port)
            .credentials(SmtpCredentials::new(
                params.username.clone(),
                params.password.expose_secret().to_owned(),
            ))
            .timeout(Some(self.timeout))
            .build();

        let result = transport.test_connection().await;
        transport.shutdown().await;

        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err(CoreError::ConnectionFailed {
                host,
                port,
                reason: "smtp_noop_failed",
            }),
            Err(err) => Err(map_lettre_error(&err, params.tls_mode, host, port)),
        }
    }

    fn build_transport(
        &self,
        host: &str,
        tls_mode: TlsMode,
        port: u16,
    ) -> Result<lettre::transport::smtp::AsyncSmtpTransportBuilder, CoreError> {
        #[cfg(test)]
        if let Some(cert_der) = &self.extra_root_cert_der {
            use lettre::transport::smtp::client::{Certificate, Tls, TlsParametersBuilder};

            let cert = Certificate::from_der(cert_der.clone())
                .map_err(|err| map_lettre_error(&err, tls_mode, host.to_owned(), port))?;
            let tls_params = TlsParametersBuilder::new(host.to_owned())
                .add_root_certificate(cert)
                .build_rustls()
                .map_err(|err| map_lettre_error(&err, tls_mode, host.to_owned(), port))?;
            let tls = match tls_mode {
                TlsMode::ImplicitTls => Tls::Wrapper(tls_params),
                TlsMode::RequiredStartTls => Tls::Required(tls_params),
            };
            return Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host).tls(tls));
        }

        match tls_mode {
            TlsMode::ImplicitTls => AsyncSmtpTransport::<Tokio1Executor>::relay(host),
            TlsMode::RequiredStartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host),
        }
        .map_err(|err| map_lettre_error(&err, tls_mode, host.to_owned(), port))
    }
}

impl SmtpBackend for LettreSmtpBackend {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            tokio::time::timeout(self.timeout, self.verify_inner(params))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: params.host.clone(),
                    port: params.port,
                    reason: "timeout",
                })?
        })
    }
}

fn is_tls_error_chain(err: &lettre::transport::smtp::Error) -> bool {
    if err.is_tls() {
        return true;
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(source) = current {
        if let Some(smtp_err) = source.downcast_ref::<lettre::transport::smtp::Error>()
            && smtp_err.is_tls()
        {
            return true;
        }
        if source.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        if let Some(io_err) = source.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_err.get_ref()
            && inner.downcast_ref::<rustls::Error>().is_some()
        {
            return true;
        }
        current = source.source();
    }
    false
}

fn map_lettre_error(
    err: &lettre::transport::smtp::Error,
    tls_mode: TlsMode,
    host: String,
    port: u16,
) -> CoreError {
    if let Some(code) = err.status() {
        match (code.severity, code.category, code.detail) {
            (
                Severity::PermanentNegativeCompletion,
                Category::Unspecified3,
                Detail::Five | Detail::Four,
            ) => return CoreError::AuthRejected { host, port },
            (Severity::PermanentNegativeCompletion, Category::Unspecified3, Detail::Zero) => {
                if tls_mode == TlsMode::RequiredStartTls {
                    return CoreError::TlsError {
                        host,
                        port,
                        reason: "starttls_unavailable",
                    };
                }
                return CoreError::AuthRejected { host, port };
            }
            (Severity::TransientNegativeCompletion, Category::MailSystem, Detail::Four)
                if tls_mode == TlsMode::RequiredStartTls =>
            {
                return CoreError::TlsError {
                    host,
                    port,
                    reason: "starttls_unavailable",
                };
            }
            (Severity::PermanentNegativeCompletion, Category::Unspecified3, Detail::Eight) => {
                return CoreError::TlsError {
                    host,
                    port,
                    reason: "starttls_unavailable",
                };
            }
            _ => {}
        }
    }

    if is_tls_error_chain(err) {
        return CoreError::TlsError {
            host,
            port,
            reason: "tls_handshake_failed",
        };
    }

    let detail = err.to_string();
    if err.is_client() && detail.contains("STARTTLS") {
        return CoreError::TlsError {
            host,
            port,
            reason: "starttls_unavailable",
        };
    }
    if err.is_response() && detail.contains("STARTTLS") {
        return CoreError::TlsError {
            host,
            port,
            reason: "pre_starttls_pipelined_data",
        };
    }

    if err.is_timeout() {
        return CoreError::ConnectionFailed {
            host,
            port,
            reason: "timeout",
        };
    }

    CoreError::ConnectionFailed {
        host,
        port,
        reason: "smtp_connection_failed",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rustls::RootCertStore;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use tokio_rustls::TlsAcceptor;

    use super::{
        ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend,
        extract_capability_code,
    };
    use crate::credentials::SecretString;
    use crate::domain::TlsMode;
    use crate::error::CoreError;

    // Self-signed ECDSA P-256 certificate for `localhost` / `127.0.0.1` (not in Windows root store).
    const TEST_SELF_SIGNED_CERT_DER: &[u8] = &[
        48, 130, 1, 62, 48, 129, 229, 160, 3, 2, 1, 2, 2, 9, 0, 191, 250, 69, 28, 157, 228, 167,
        92, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 48, 20, 49, 18, 48, 16, 6, 3, 85, 4, 3,
        19, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116, 48, 32, 23, 13, 50, 54, 49, 49, 51, 48,
        48, 50, 52, 53, 53, 53, 90, 24, 15, 50, 48, 55, 54, 49, 50, 48, 49, 48, 50, 52, 53, 53,
        53, 90, 48, 20, 49, 18, 48, 16, 6, 3, 85, 4, 3, 19, 9, 108, 111, 99, 97, 108, 104, 111,
        115, 116, 48, 89, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206, 61, 3,
        1, 7, 3, 66, 0, 4, 246, 223, 22, 158, 120, 255, 160, 58, 247, 146, 211, 19, 255, 244, 12,
        24, 8, 110, 8, 55, 191, 22, 52, 226, 170, 179, 226, 145, 207, 161, 228, 31, 204, 8, 69,
        71, 13, 78, 208, 98, 132, 116, 145, 158, 156, 189, 8, 231, 135, 121, 50, 182, 71, 198,
        177, 71, 77, 207, 31, 101, 218, 52, 238, 8, 163, 30, 48, 28, 48, 26, 6, 3, 85, 29, 17, 4,
        19, 48, 17, 130, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116, 135, 4, 127, 0, 0, 1, 48,
        10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2, 3, 72, 0, 48, 69, 2, 33, 0, 253, 171, 238, 150,
        142, 149, 143, 176, 49, 168, 246, 73, 61, 89, 116, 41, 182, 102, 233, 198, 42, 6, 203,
        215, 199, 160, 167, 213, 204, 59, 143, 240, 2, 32, 20, 221, 131, 137, 190, 254, 188, 19,
        39, 188, 78, 172, 6, 137, 186, 57, 99, 96, 67, 244, 76, 8, 142, 129, 43, 31, 113, 240,
        149, 68, 120, 220,
    ];

    const TEST_SELF_SIGNED_KEY_PKCS8_DER: &[u8] = &[
        48, 129, 162, 2, 1, 0, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206,
        61, 3, 1, 7, 4, 121, 48, 119, 2, 1, 1, 4, 32, 141, 110, 102, 52, 33, 251, 134, 40, 253,
        65, 217, 5, 150, 216, 20, 126, 68, 238, 111, 149, 216, 183, 137, 209, 176, 83, 64, 211,
        219, 89, 139, 255, 160, 10, 6, 8, 42, 134, 72, 206, 61, 3, 1, 7, 161, 68, 3, 66, 0, 4,
        246, 223, 22, 158, 120, 255, 160, 58, 247, 146, 211, 19, 255, 244, 12, 24, 8, 110, 8, 55,
        191, 22, 52, 226, 170, 179, 226, 145, 207, 161, 228, 31, 204, 8, 69, 71, 13, 78, 208, 98,
        132, 116, 145, 158, 156, 189, 8, 231, 135, 121, 50, 182, 71, 198, 177, 71, 77, 207, 31,
        101, 218, 52, 238, 8, 160, 13, 48, 11, 6, 3, 85, 29, 15, 49, 4, 3, 2, 0, 128,
    ];

    fn test_tls_acceptor() -> TlsAcceptor {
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
                    let resp = format!("* CAPABILITY {post_tls_caps}\r\n{tag} OK CAPABILITY completed\r\n");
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

    async fn drive_mock_smtp_post_tls<S>(
        stream: S,
        send_greeting: bool,
        auth_response: &'static str,
    ) where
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
            drive_mock_imap_post_tls(tls, Some("* BYE server busy\r\n"), "IMAP4rev1", true, cap)
                .await;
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
                    let _ = reader.get_mut().write_all(b"220 Ready to start TLS\r\n").await;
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
            drive_mock_smtp_post_tls(tls, true, "535 5.7.8 Authentication credentials invalid\r\n")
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
            drive_mock_smtp_post_tls(tls, true, "454 4.7.0 Temporary authentication failure\r\n")
                .await;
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
    async fn imap_and_smtp_verification_enforce_timeout_on_stalled_server() {
        use std::sync::atomic::{AtomicBool, Ordering};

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
}
