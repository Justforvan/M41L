//! Live IMAP TLS 1.2+ connection verifier (`tokio-rustls` + `async-imap`).

mod session;

use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::time::Duration;

use async_imap::imap_proto;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use session::RustlsImapSession;
use super::{
    BoxFuture, ConnectionParams, DEFAULT_COMMAND_WATCHDOG, DEFAULT_VERIFY_TIMEOUT,
    ImapBackend, ImapSyncSession, build_tls_client_config,
};
use crate::domain::TlsMode;
use crate::error::CoreError;

const MAX_PRE_TLS_LINE_BYTES: usize = 8192;
const MAX_PRE_TLS_LINES: usize = 64;
const MAX_IDLE_CYCLE_SECS: u64 = 25 * 60;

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
    pub(super) fn with_test_tls_config(
        timeout: Duration,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Self {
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
        enable_tcp_keepalive(&tcp);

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

        // Issue a fresh CAPABILITY inside TLS and abort before LOGIN if LOGINDISABLED is advertised.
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
    fn supports_sync(&self) -> bool {
        true
    }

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

    fn open_sync_session<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<Box<dyn ImapSyncSession>, CoreError>> {
        Box::pin(async move {
            let watchdog = self.timeout.min(DEFAULT_COMMAND_WATCHDOG);
            let mut session = tokio::time::timeout(watchdog, self.login_inner(params))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: params.host.clone(),
                    port: params.port,
                    reason: "timeout",
                })??;

            let caps = tokio::time::timeout(watchdog, session.capabilities())
                .await
                .ok()
                .and_then(|res| res.ok());
            let has_cap = |name: &str| caps.as_ref().is_some_and(|c| c.has_str(name));

            Ok(Box::new(RustlsImapSession {
                host: params.host.clone(),
                port: params.port,
                watchdog,
                supports_idle: has_cap("IDLE"),
                supports_move: has_cap("MOVE"),
                supports_uidplus: has_cap("UIDPLUS"),
                session: Some(session),
            }) as Box<dyn ImapSyncSession>)
        })
    }
}

fn enable_tcp_keepalive(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    #[cfg(windows)]
    {
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const u8,
                optlen: i32,
            ) -> i32;
        }
        const SOL_SOCKET: i32 = 0xffff;
        const SO_KEEPALIVE: i32 = 0x0008;
        let enable: i32 = 1;
        let raw = stream.as_raw_socket() as usize;
        // SAFETY: `raw` is a valid Winsock handle owned by `stream`; `enable` lives for the call.
        let _ = unsafe {
            setsockopt(
                raw,
                SOL_SOCKET,
                SO_KEEPALIVE,
                (&raw const enable).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            )
        };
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

pub(super) fn extract_capability_code(line: &str) -> Option<&str> {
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
