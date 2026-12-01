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

use crate::credentials::SecretString;
use crate::domain::TlsMode;
use crate::error::CoreError;

pub use imap::RustlsImapBackend;
pub use smtp::LettreSmtpBackend;

/// Object-safe boxed future alias for async backend ports.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(15);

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
