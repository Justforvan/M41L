//! Live SMTP TLS 1.2+ connection verifier backed by `lettre::AsyncSmtpConnection`.

use std::time::Duration;

use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, DEFAULT_MECHANISMS};
#[cfg(test)]
use lettre::transport::smtp::client::Certificate;
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::transport::smtp::response::{Category, Detail, Severity};

use super::{BoxFuture, ConnectionParams, DEFAULT_VERIFY_TIMEOUT, SmtpBackend};
use crate::domain::TlsMode;
use crate::error::CoreError;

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
    pub(super) fn with_test_root_cert(timeout: Duration, cert_der: Vec<u8>) -> Self {
        Self {
            timeout,
            extra_root_cert_der: Some(cert_der),
        }
    }

    fn build_tls_parameters(
        &self,
        host: &str,
        tls_mode: TlsMode,
        port: u16,
    ) -> Result<TlsParameters, CoreError> {
        #[cfg(test)]
        if let Some(cert_der) = &self.extra_root_cert_der {
            let cert = Certificate::from_der(cert_der.clone())
                .map_err(|err| map_lettre_error(&err, true, tls_mode, host.to_owned(), port))?;
            return TlsParameters::builder(host.to_owned())
                .add_root_certificate(cert)
                .build_rustls()
                .map_err(|err| map_lettre_error(&err, true, tls_mode, host.to_owned(), port));
        }

        TlsParameters::builder(host.to_owned())
            .build_rustls()
            .map_err(|err| map_lettre_error(&err, true, tls_mode, host.to_owned(), port))
    }

    async fn connect_and_verify(
        &self,
        params: &ConnectionParams,
    ) -> Result<AsyncSmtpConnection, CoreError> {
        let host = params.host.clone();
        let port = params.port;
        let tls_params = self.build_tls_parameters(&host, params.tls_mode, port)?;
        let hello = ClientId::default();

        let mut conn = match params.tls_mode {
            TlsMode::ImplicitTls => AsyncSmtpConnection::connect_tokio1(
                (host.as_str(), port),
                Some(self.timeout),
                &hello,
                Some(tls_params),
                None,
            )
            .await
            .map_err(|err| map_lettre_error(&err, true, params.tls_mode, host.clone(), port))?,
            TlsMode::RequiredStartTls => {
                let mut conn = AsyncSmtpConnection::connect_tokio1(
                    (host.as_str(), port),
                    Some(self.timeout),
                    &hello,
                    None,
                    None,
                )
                .await
                .map_err(|err| map_lettre_error(&err, true, params.tls_mode, host.clone(), port))?;
                if let Err(err) = conn.starttls(tls_params, &hello).await {
                    let pre_tls = !conn.is_encrypted();
                    return Err(map_lettre_error(
                        &err,
                        pre_tls,
                        params.tls_mode,
                        host,
                        port,
                    ));
                }
                conn
            }
        };

        let creds = SmtpCredentials::new(
            params.username.clone(),
            params.password.expose_secret().to_owned(),
        );
        conn.auth(DEFAULT_MECHANISMS, &creds)
            .await
            .map_err(|err| map_lettre_error(&err, false, params.tls_mode, host.clone(), port))?;

        if !conn.test_connected().await {
            return Err(CoreError::ConnectionFailed {
                host,
                port,
                reason: "smtp_noop_failed",
            });
        }

        Ok(conn)
    }
}

impl SmtpBackend for LettreSmtpBackend {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let mut conn = tokio::time::timeout(self.timeout, self.connect_and_verify(params))
                .await
                .map_err(|_| CoreError::ConnectionFailed {
                    host: params.host.clone(),
                    port: params.port,
                    reason: "timeout",
                })??;
            // Bound best-effort QUIT outside the verify deadline so a slow QUIT cannot fail a verified session.
            let quit_timeout = Duration::from_secs(2)
                .min(self.timeout / 2)
                .max(Duration::from_millis(50));
            let _ = tokio::time::timeout(quit_timeout, conn.quit()).await;
            Ok(())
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
    pre_tls: bool,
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
                if pre_tls && tls_mode == TlsMode::RequiredStartTls {
                    return CoreError::TlsError {
                        host,
                        port,
                        reason: "starttls_unavailable",
                    };
                }
                return CoreError::AuthRejected { host, port };
            }
            (Severity::TransientNegativeCompletion, Category::MailSystem, Detail::Four)
                if pre_tls && tls_mode == TlsMode::RequiredStartTls =>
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
    if pre_tls && err.is_client() && detail.contains("STARTTLS") {
        return CoreError::TlsError {
            host,
            port,
            reason: "starttls_unavailable",
        };
    }
    if pre_tls && err.is_response() && detail.contains("STARTTLS") {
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
