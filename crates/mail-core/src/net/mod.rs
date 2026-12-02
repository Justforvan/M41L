//! Mandatory TLS 1.2+ (`ring` + `rustls-platform-verifier`) IMAP and SMTP connection verifiers.

mod imap;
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
use crate::domain::TlsMode;
use crate::error::CoreError;
use crate::sync::folders::RemoteMailbox;

pub use imap::RustlsImapBackend;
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

/// Authenticated IMAP sync session port supporting discovery, windowed fetch, and `IDLE`.
pub trait ImapSyncSession: Send {
    fn supports_idle(&self) -> bool;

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
