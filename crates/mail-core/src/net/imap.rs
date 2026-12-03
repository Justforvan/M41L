//! Live IMAP TLS 1.2+ connection verifier (`tokio-rustls` + `async-imap`).

use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::time::Duration;

use async_imap::imap_proto;
use async_imap::types::Flag;
use futures_util::StreamExt;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;

use super::{
    BoxFuture, ConnectionParams, DEFAULT_COMMAND_WATCHDOG, DEFAULT_VERIFY_TIMEOUT,
    FetchedFullMessage, FetchedHeader, IdleOutcome, ImapBackend, ImapSyncSession, SelectedMailbox,
    build_tls_client_config,
};
use crate::domain::{TlsMode, canonical_remote_folder_name};
use crate::error::CoreError;
use crate::sync::folders::{RemoteMailbox, SpecialUse};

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

            let supports_idle = tokio::time::timeout(watchdog, session.capabilities())
                .await
                .ok()
                .and_then(|res| res.ok())
                .is_some_and(|caps| caps.has_str("IDLE"));

            Ok(Box::new(RustlsImapSession {
                host: params.host.clone(),
                port: params.port,
                watchdog,
                supports_idle,
                session: Some(session),
            }) as Box<dyn ImapSyncSession>)
        })
    }
}

type LiveSession = async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>;

struct RustlsImapSession {
    host: String,
    port: u16,
    watchdog: Duration,
    supports_idle: bool,
    session: Option<LiveSession>,
}

impl RustlsImapSession {
    fn session_mut(&mut self) -> Result<&mut LiveSession, CoreError> {
        self.session.as_mut().ok_or_else(|| CoreError::ConnectionFailed {
            host: self.host.clone(),
            port: self.port,
            reason: "imap_session_closed",
        })
    }

    fn map_err(&self, reason: &'static str) -> CoreError {
        CoreError::ConnectionFailed {
            host: self.host.clone(),
            port: self.port,
            reason,
        }
    }
}

impl ImapSyncSession for RustlsImapSession {
    fn supports_idle(&self) -> bool {
        self.supports_idle
    }

    fn list_mailboxes(&mut self) -> BoxFuture<'_, Result<Vec<RemoteMailbox>, CoreError>> {
        Box::pin(async move {
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let session = self.session_mut()?;

            let mailboxes = tokio::time::timeout(watchdog, async {
                let mut stream = session.list(None, Some("*")).await.map_err(|_| {
                    CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_list_failed",
                    }
                })?;
                let mut out = Vec::new();
                while let Some(item) = stream.next().await {
                    let name = item.map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_list_stream_failed",
                    })?;
                    let mut selectable = true;
                    let mut special_use = None;
                    for attr in name.attributes() {
                        match attr {
                            async_imap::types::NameAttribute::NoSelect => selectable = false,
                            async_imap::types::NameAttribute::Extension(cow) => {
                                if special_use.is_none() {
                                    special_use = SpecialUse::from_imap_attr(cow.as_ref());
                                }
                            }
                            other => {
                                let dbg = format!("{other:?}");
                                if special_use.is_none() {
                                    special_use = SpecialUse::from_imap_attr(&dbg);
                                }
                            }
                        }
                    }
                    out.push(RemoteMailbox {
                        name: canonical_remote_folder_name(name.name()),
                        special_use,
                        selectable,
                    });
                }
                Ok::<_, CoreError>(out)
            })
            .await
            .map_err(|_| self.map_err("imap_list_timeout"))??;

            Ok(mailboxes)
        })
    }

    fn select_mailbox<'a>(
        &'a mut self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<SelectedMailbox, CoreError>> {
        Box::pin(async move {
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let session = self.session_mut()?;

            let mailbox = tokio::time::timeout(watchdog, session.examine(name))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_select_timeout",
                })?
                .map_err(|_| CoreError::ConnectionFailed {
                    host,
                    port,
                    reason: "imap_select_failed",
                })?;

            Ok(SelectedMailbox {
                uidvalidity: mailbox.uid_validity.unwrap_or(0),
                exists: mailbox.exists,
            })
        })
    }

    fn uid_search_since<'a>(
        &'a mut self,
        since_date_imap: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>> {
        Box::pin(async move {
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let query = format!("SINCE {since_date_imap}");
            let session = self.session_mut()?;

            let set = tokio::time::timeout(watchdog, session.uid_search(&query))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_search_timeout",
                })?
                .map_err(|_| CoreError::ConnectionFailed {
                    host,
                    port,
                    reason: "imap_search_failed",
                })?;

            let mut uids: Vec<u32> = set.into_iter().collect();
            uids.sort_unstable();
            Ok(uids)
        })
    }

    fn uid_search_all(&mut self) -> BoxFuture<'_, Result<Vec<u32>, CoreError>> {
        Box::pin(async move {
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let session = self.session_mut()?;

            let set = tokio::time::timeout(watchdog, session.uid_search("ALL"))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_search_timeout",
                })?
                .map_err(|_| CoreError::ConnectionFailed {
                    host,
                    port,
                    reason: "imap_search_failed",
                })?;

            let mut uids: Vec<u32> = set.into_iter().collect();
            uids.sort_unstable();
            Ok(uids)
        })
    }

    fn uid_fetch_headers<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedHeader>, CoreError>> {
        Box::pin(async move {
            if uids.is_empty() {
                return Ok(Vec::new());
            }
            let uid_set = format_uid_set(uids);
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let session = self.session_mut()?;

            let items = tokio::time::timeout(watchdog, async {
                let mut stream = session
                    .uid_fetch(
                        &uid_set,
                        "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])",
                    )
                    .await
                    .map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_fetch_headers_failed",
                    })?;
                let requested: std::collections::HashSet<u32> = uids.iter().copied().collect();
                let mut out = Vec::with_capacity(uids.len());
                while let Some(item) = stream.next().await {
                    let fetch = item.map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_fetch_headers_stream_failed",
                    })?;
                    let Some(uid) = fetch.uid else { continue };
                    let Some(raw_header) = fetch.header().or_else(|| fetch.body()) else {
                        continue;
                    };
                    if !requested.contains(&uid) {
                        continue;
                    }
                    let (is_unread, is_starred) = parse_imap_flags(fetch.flags());
                    let internal_date_ms = fetch
                        .internal_date()
                        .map(|dt| dt.timestamp_millis());
                    let size_bytes = u64::from(fetch.size.unwrap_or(0));
                    let bodystructure_json = fetch.bodystructure().map(|bs| format!("{bs:?}"));
                    let header_bytes = raw_header.to_vec();
                    out.push(FetchedHeader {
                        uid,
                        internal_date_ms,
                        size_bytes,
                        is_unread,
                        is_starred,
                        bodystructure_json,
                        header_bytes,
                    });
                }
                Ok::<_, CoreError>(out)
            })
            .await
            .map_err(|_| self.map_err("imap_fetch_headers_timeout"))??;

            Ok(items)
        })
    }

    fn uid_fetch_rfc822<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedFullMessage>, CoreError>> {
        Box::pin(async move {
            if uids.is_empty() {
                return Ok(Vec::new());
            }
            let uid_set = format_uid_set(uids);
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let session = self.session_mut()?;

            let items = tokio::time::timeout(watchdog, async {
                let mut stream = session
                    .uid_fetch(
                        &uid_set,
                        "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[])",
                    )
                    .await
                    .map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_fetch_rfc822_failed",
                    })?;
                let requested: std::collections::HashSet<u32> = uids.iter().copied().collect();
                let mut out = Vec::with_capacity(uids.len());
                while let Some(item) = stream.next().await {
                    let fetch = item.map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_fetch_rfc822_stream_failed",
                    })?;
                    let Some(uid) = fetch.uid else { continue };
                    let Some(raw_body) = fetch.body() else {
                        continue;
                    };
                    if !requested.contains(&uid) {
                        continue;
                    }
                    let (is_unread, is_starred) = parse_imap_flags(fetch.flags());
                    let internal_date_ms = fetch
                        .internal_date()
                        .map(|dt| dt.timestamp_millis());
                    let rfc822_bytes = raw_body.to_vec();
                    let size_bytes = u64::from(fetch.size.unwrap_or(0)).max(rfc822_bytes.len() as u64);
                    let bodystructure_json = fetch.bodystructure().map(|bs| format!("{bs:?}"));
                    out.push(FetchedFullMessage {
                        uid,
                        internal_date_ms,
                        size_bytes,
                        is_unread,
                        is_starred,
                        bodystructure_json,
                        rfc822_bytes,
                    });
                }
                Ok::<_, CoreError>(out)
            })
            .await
            .map_err(|_| self.map_err("imap_fetch_rfc822_timeout"))??;

            Ok(items)
        })
    }

    fn idle_until(
        &mut self,
        max_duration: Duration,
        interrupt: Arc<Notify>,
    ) -> BoxFuture<'_, Result<IdleOutcome, CoreError>> {
        Box::pin(async move {
            let watchdog = self.watchdog;
            let host = self.host.clone();
            let port = self.port;
            let cycle = max_duration.min(Duration::from_secs(MAX_IDLE_CYCLE_SECS));

            let session = self.session.take().ok_or_else(|| CoreError::ConnectionFailed {
                host: host.clone(),
                port,
                reason: "imap_session_closed",
            })?;

            let mut idle = session.idle();
            tokio::time::timeout(watchdog, idle.init())
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_idle_init_timeout",
                })?
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_idle_init_failed",
                })?;

            let (idle_fut, stop_source) = idle.wait();
            let outcome = tokio::select! {
                res = idle_fut => {
                    res.map_err(|_| CoreError::ConnectionFailed {
                        host: host.clone(),
                        port,
                        reason: "imap_idle_wait_failed",
                    })?;
                    IdleOutcome::MailboxChanged
                }
                _ = tokio::time::sleep(cycle) => {
                    drop(stop_source);
                    IdleOutcome::CycleElapsed
                }
                _ = interrupt.notified() => {
                    drop(stop_source);
                    IdleOutcome::Interrupted
                }
            };

            let restored = tokio::time::timeout(watchdog, idle.done())
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: host.clone(),
                    port,
                    reason: "imap_idle_done_timeout",
                })?
                .map_err(|_| CoreError::ConnectionFailed {
                    host,
                    port,
                    reason: "imap_idle_done_failed",
                })?;
            self.session = Some(restored);
            Ok(outcome)
        })
    }

    fn logout(mut self: Box<Self>) -> BoxFuture<'static, Result<(), CoreError>> {
        Box::pin(async move {
            if let Some(mut session) = self.session.take() {
                let logout_timeout = Duration::from_secs(2).min(self.watchdog);
                let _ = tokio::time::timeout(logout_timeout, session.logout()).await;
            }
            Ok(())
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

fn format_uid_set(uids: &[u32]) -> String {
    let mut out = String::new();
    for (idx, uid) in uids.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        use std::fmt::Write;
        let _ = write!(out, "{uid}");
    }
    out
}

fn parse_imap_flags<'a>(flags: impl Iterator<Item = Flag<'a>>) -> (bool, bool) {
    let mut seen = false;
    let mut flagged = false;
    for flag in flags {
        match flag {
            Flag::Seen => seen = true,
            Flag::Flagged => flagged = true,
            _ => {}
        }
    }
    (!seen, flagged)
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
