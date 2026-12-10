//! Mandatory TLS 1.2+ (`ring` + `rustls-platform-verifier`) IMAP and SMTP connection verifiers.

mod imap;
pub mod remote_images;
mod smtp;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt;
use tokio::sync::Notify;

use crate::credentials::SecretString;
use crate::domain::{AccountId, TlsMode};
use crate::error::CoreError;
use crate::sync::folders::RemoteMailbox;

pub use imap::RustlsImapBackend;
pub use remote_images::RemoteImageFetcher;
pub use smtp::LettreSmtpBackend;

/// Object-safe boxed future alias for async backend ports.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_COMMAND_WATCHDOG: Duration = Duration::from_secs(15);

/// Connection parameters passed to live IMAP and SMTP verifiers.
#[derive(Debug, Clone)]
pub struct ConnectionParams {
    pub host: String,
    pub port: u16,
    pub tls_mode: TlsMode,
    pub username: String,
    pub password: SecretString,
}

/// Selected IMAP mailbox metadata returned by `SELECT`/`EXAMINE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedMailbox {
    pub uidvalidity: u32,
    pub exists: u32,
}

/// Header + metadata payload returned by `UID FETCH` for `>90d` or oversized messages.
#[derive(Debug, Clone)]
pub struct FetchedHeader {
    pub uid: u32,
    pub internal_date_ms: Option<i64>,
    pub size_bytes: u64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub bodystructure_json: Option<String>,
    pub header_bytes: Vec<u8>,
}

/// Full RFC 822 message payload returned by `UID FETCH` for `<90d` messages within size caps.
#[derive(Debug, Clone)]
pub struct FetchedFullMessage {
    pub uid: u32,
    pub internal_date_ms: Option<i64>,
    pub size_bytes: u64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub bodystructure_json: Option<String>,
    pub rfc822_bytes: Vec<u8>,
}

/// Outcome of an IMAP `IDLE` wait cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleOutcome {
    MailboxChanged,
    CycleElapsed,
    Interrupted,
}

/// System flags mutated by offline triage replay (`UID STORE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFlag {
    Seen,
    Flagged,
    Deleted,
}

impl RemoteFlag {
    pub const fn as_imap(self) -> &'static str {
        match self {
            Self::Seen => "\\Seen",
            Self::Flagged => "\\Flagged",
            Self::Deleted => "\\Deleted",
        }
    }
}

/// Formats a normalized `rfc_message_id` as the IMAP quoted string `"<id>"` for
/// `SEARCH HEADER Message-ID`, escaping `\` and `"`. Returns `None` for CR/LF or non-ASCII input.
pub fn imap_quoted_message_id(rfc_message_id: &str) -> Option<String> {
    if rfc_message_id.is_empty()
        || !rfc_message_id.is_ascii()
        || rfc_message_id.contains(['\0', '\r', '\n'])
    {
        return None;
    }
    let mut out = String::with_capacity(rfc_message_id.len() + 4);
    out.push_str("\"<");
    for ch in rfc_message_id.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push_str(">\"");
    Some(out)
}

/// Authenticated IMAP sync session port supporting discovery, windowed fetch, `IDLE`, and
/// offline triage replay (read-write `SELECT`, `UID STORE`/`MOVE`/`COPY`/`EXPUNGE`).
pub trait ImapSyncSession: Send {
    fn supports_idle(&self) -> bool;

    /// `true` when the server advertises RFC 6851 `MOVE`.
    fn supports_move(&self) -> bool;

    /// `true` when the server advertises RFC 4315 `UIDPLUS` (`UID EXPUNGE`).
    fn supports_uidplus(&self) -> bool;

    fn list_mailboxes(&mut self) -> BoxFuture<'_, Result<Vec<RemoteMailbox>, CoreError>>;

    fn select_mailbox<'a>(
        &'a mut self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<SelectedMailbox, CoreError>>;

    fn uid_search_since<'a>(
        &'a mut self,
        since_date_imap: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>>;

    fn uid_search_all(&mut self) -> BoxFuture<'_, Result<Vec<u32>, CoreError>>;

    fn uid_fetch_headers<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedHeader>, CoreError>>;

    fn uid_fetch_rfc822<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedFullMessage>, CoreError>>;

    fn idle_until(
        &mut self,
        max_duration: Duration,
        interrupt: Arc<Notify>,
    ) -> BoxFuture<'_, Result<IdleOutcome, CoreError>>;

    /// Read-write `SELECT` (`select_mailbox` uses read-only `EXAMINE`). A server `NO`/`BAD`
    /// maps to `imap_select_failed`; transport failures map to other reasons.
    fn select_mailbox_rw<'a>(
        &'a mut self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<SelectedMailbox, CoreError>>;

    /// `UID SEARCH UID n` in the selected mailbox.
    fn uid_exists(&mut self, uid: u32) -> BoxFuture<'_, Result<bool, CoreError>>;

    /// `UID STORE n +FLAGS.SILENT (flag)` when `add`, else `-FLAGS.SILENT`.
    /// A server `NO`/`BAD` maps to `imap_command_rejected`.
    fn uid_store_flag(
        &mut self,
        uid: u32,
        flag: RemoteFlag,
        add: bool,
    ) -> BoxFuture<'_, Result<(), CoreError>>;

    /// `UID MOVE n dest`. A server `NO`/`BAD` maps to `imap_command_rejected`.
    fn uid_move<'a>(&'a mut self, uid: u32, dest: &'a str) -> BoxFuture<'a, Result<(), CoreError>>;

    /// `UID COPY n dest`. A server `NO`/`BAD` maps to `imap_command_rejected`.
    fn uid_copy<'a>(&'a mut self, uid: u32, dest: &'a str) -> BoxFuture<'a, Result<(), CoreError>>;

    /// `UID EXPUNGE n` (requires `UIDPLUS`; never a plain `EXPUNGE`).
    fn uid_expunge(&mut self, uid: u32) -> BoxFuture<'_, Result<(), CoreError>>;

    /// `UID SEARCH HEADER Message-ID "<id>"` in the selected mailbox, ascending. Invalid ids
    /// (see `imap_quoted_message_id`) and server `NO`/`BAD` yield an empty result.
    fn uid_search_message_id<'a>(
        &'a mut self,
        rfc_message_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>>;

    /// `APPEND <mailbox> (\Seen) {size}` with the stored RFC 822 bytes. A server `NO`/`BAD` maps
    /// to `imap_command_rejected`; transport failures map to other reasons.
    fn append_message<'a>(
        &'a mut self,
        mailbox: &'a str,
        rfc822_bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<(), CoreError>>;

    fn logout(self: Box<Self>) -> BoxFuture<'static, Result<(), CoreError>>;
}

/// Abstract IMAP backend port for live TLS/authentication verification and sync sessions.
pub trait ImapBackend: Send + Sync {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>>;

    /// Returns `true` if this backend supports opening persistent sync sessions (`open_sync_session`).
    fn supports_sync(&self) -> bool {
        false
    }

    fn open_sync_session<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<Box<dyn ImapSyncSession>, CoreError>> {
        Box::pin(async move {
            Err(CoreError::ConnectionFailed {
                host: params.host.clone(),
                port: params.port,
                reason: "sync_session_unsupported",
            })
        })
    }
}

/// Abstract SMTP backend port for live TLS/authentication verification, pooled delivery, and
/// per-account transport lifecycle.
pub trait SmtpBackend: Send + Sync {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>>;

    /// Sends one prebuilt RFC 822 message with an explicit envelope (Bcc included) over the
    /// per-account pooled transport.
    fn send_raw<'a>(&'a self, request: SmtpSendRequest) -> BoxFuture<'a, Result<(), SmtpFailure>> {
        let _ = request;
        Box::pin(async move {
            Err(SmtpFailure {
                code: None,
                class: "smtp_unsupported",
                delivery_unknown: false,
            })
        })
    }

    /// Drops the pooled transport for `account_id` after connection edits or account removal.
    fn drop_account(&self, _account_id: &AccountId) {}
}

/// Fully owned SMTP delivery request so pooled sends can outlive caller borrows.
#[derive(Clone)]
pub struct SmtpSendRequest {
    pub account_id: AccountId,
    pub host: String,
    pub port: u16,
    pub tls_mode: TlsMode,
    pub username: String,
    pub password: SecretString,
    /// SMTP envelope reverse path (`MAIL FROM`).
    pub envelope_from: String,
    /// SMTP envelope forward paths (`RCPT TO`, including Bcc).
    pub recipients: Vec<String>,
    /// Full canonical RFC 822 bytes.
    pub eml: Vec<u8>,
}

/// Redacted SMTP delivery failure: status code when the server replied, a structural class, and
/// whether the message may still have been accepted (post-DATA ambiguity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpFailure {
    pub code: Option<u16>,
    pub class: &'static str,
    pub delivery_unknown: bool,
}

/// Builds a strict TLS 1.2+ `rustls` client configuration using `ring` and the Windows OS cert store.
pub fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, CoreError> {
    // deny.toml bans aws-lc-rs to keep static-CRT Windows builds toolchain-free.
    #[allow(deprecated)]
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
