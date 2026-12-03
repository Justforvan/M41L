//! Live `ImapSyncSession` implementation over `async-imap` + `tokio-rustls`.

use std::sync::Arc;
use std::time::Duration;

use async_imap::types::Flag;
use futures_util::StreamExt;
use tokio::net::TcpStream;
use tokio::sync::Notify;

use super::MAX_IDLE_CYCLE_SECS;
use crate::domain::canonical_remote_folder_name;
use crate::error::CoreError;
use crate::net::{
    BoxFuture, FetchedFullMessage, FetchedHeader, IdleOutcome, ImapSyncSession, SelectedMailbox,
};
use crate::sync::folders::{RemoteMailbox, SpecialUse};

pub(super) type LiveSession = async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>;

pub(super) struct RustlsImapSession {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) watchdog: Duration,
    pub(super) supports_idle: bool,
    pub(super) session: Option<LiveSession>,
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
