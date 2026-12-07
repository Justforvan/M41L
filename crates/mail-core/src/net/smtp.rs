//! Live SMTP TLS 1.2+ verifier and per-account pooled delivery backed by `lettre`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use lettre::address::{Address, Envelope};
use lettre::transport::smtp::PoolConfig;
use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{AsyncSmtpConnection, Tls, TlsParameters};
#[cfg(test)]
use lettre::transport::smtp::client::{Certificate, CertificateStore};
use lettre::transport::smtp::extension::ClientId;
use lettre::transport::smtp::response::{Category, Detail, Severity};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

use super::{
    BoxFuture, ConnectionParams, DEFAULT_VERIFY_TIMEOUT, SmtpBackend, SmtpFailure, SmtpSendRequest,
};
use crate::domain::{AccountId, TlsMode};
use crate::error::CoreError;

/// Upper bound for one pooled SMTP delivery (connection, auth, DATA) including attachments.
pub const SMTP_SEND_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
struct PooledTransport {
    host: String,
    port: u16,
    tls_mode: TlsMode,
    username: String,
    password_fingerprint: String,
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl PooledTransport {
    fn matches(&self, request: &SmtpSendRequest) -> bool {
        self.host == request.host
            && self.port == request.port
            && self.tls_mode == request.tls_mode
            && self.username == request.username
            && self.password_fingerprint == password_fingerprint(request.password.expose_secret())
    }
}

/// SHA-256 hex over the password so the pool can detect credential edits without storing plaintext.
fn password_fingerprint(password: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, password.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Live SMTP verifier and per-account pooled delivery backend (`ring` + `rustls-platform-verifier`).
pub struct LettreSmtpBackend {
    timeout: Duration,
    transports: StdMutex<HashMap<AccountId, PooledTransport>>,
    #[cfg(test)]
    extra_root_cert_der: Option<Vec<u8>>,
    #[cfg(test)]
    send_timeout: Duration,
}

impl Clone for LettreSmtpBackend {
    fn clone(&self) -> Self {
        let transports = self
            .transports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Self {
            timeout: self.timeout,
            transports: StdMutex::new(transports),
            #[cfg(test)]
            extra_root_cert_der: self.extra_root_cert_der.clone(),
            #[cfg(test)]
            send_timeout: self.send_timeout,
        }
    }
}

impl fmt::Debug for LettreSmtpBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LettreSmtpBackend")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Default for LettreSmtpBackend {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_VERIFY_TIMEOUT,
            transports: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            extra_root_cert_der: None,
            #[cfg(test)]
            send_timeout: SMTP_SEND_TIMEOUT,
        }
    }
}

impl LettreSmtpBackend {
    /// Creates an SMTP verifier with a custom timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            transports: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            extra_root_cert_der: None,
            #[cfg(test)]
            send_timeout: SMTP_SEND_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(super) fn with_test_root_cert(timeout: Duration, cert_der: Vec<u8>) -> Self {
        Self {
            timeout,
            transports: StdMutex::new(HashMap::new()),
            extra_root_cert_der: Some(cert_der),
            send_timeout: SMTP_SEND_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(super) fn with_test_send_timeout(mut self, send_timeout: Duration) -> Self {
        self.send_timeout = send_timeout;
        self
    }

    fn send_timeout(&self) -> Duration {
        #[cfg(test)]
        {
            self.send_timeout
        }
        #[cfg(not(test))]
        {
            SMTP_SEND_TIMEOUT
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
                .certificate_store(CertificateStore::None)
                .add_root_certificate(cert)
                .build_rustls()
                .map_err(|err| map_lettre_error(&err, true, tls_mode, host.to_owned(), port));
        }

        TlsParameters::builder(host.to_owned())
            .build_rustls()
            .map_err(|err| map_lettre_error(&err, true, tls_mode, host.to_owned(), port))
    }

    fn transport_for(
        &self,
        request: &SmtpSendRequest,
    ) -> Result<AsyncSmtpTransport<Tokio1Executor>, SmtpFailure> {
        {
            let guard = self
                .transports
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(pooled) = guard.get(&request.account_id)
                && pooled.matches(request)
            {
                return Ok(pooled.transport.clone());
            }
        }

        let tls_parameters = self
            .build_tls_parameters(&request.host, request.tls_mode, request.port)
            .map_err(|_| SmtpFailure {
                code: None,
                class: "smtp_tls",
                delivery_unknown: false,
            })?;
        let builder = match request.tls_mode {
            TlsMode::ImplicitTls => AsyncSmtpTransport::<Tokio1Executor>::relay(&request.host),
            TlsMode::RequiredStartTls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&request.host)
            }
        }
        .map_err(|_| SmtpFailure {
            code: None,
            class: "smtp_config",
            delivery_unknown: false,
        })?;
        let tls = match request.tls_mode {
            TlsMode::ImplicitTls => Tls::Wrapper(tls_parameters),
            TlsMode::RequiredStartTls => Tls::Required(tls_parameters),
        };
        let transport = builder
            .port(request.port)
            .tls(tls)
            .credentials(SmtpCredentials::new(
                request.username.clone(),
                request.password.expose_secret().to_owned(),
            ))
            .authentication(DEFAULT_MECHANISMS.to_vec())
            .timeout(Some(SMTP_SEND_TIMEOUT))
            .pool_config(PoolConfig::new().max_size(1))
            .build();

        let mut guard = self
            .transports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            request.account_id.clone(),
            PooledTransport {
                host: request.host.clone(),
                port: request.port,
                tls_mode: request.tls_mode,
                username: request.username.clone(),
                password_fingerprint: password_fingerprint(request.password.expose_secret()),
                transport: transport.clone(),
            },
        );
        Ok(transport)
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
                    return Err(map_lettre_error(&err, pre_tls, params.tls_mode, host, port));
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

    fn send_raw<'a>(&'a self, request: SmtpSendRequest) -> BoxFuture<'a, Result<(), SmtpFailure>> {
        Box::pin(async move {
            let transport = self.transport_for(&request)?;
            let from = request
                .envelope_from
                .parse::<Address>()
                .map_err(|_| envelope_failure())?;
            let recipients = request
                .recipients
                .iter()
                .map(|raw| raw.parse::<Address>().map_err(|_| envelope_failure()))
                .collect::<Result<Vec<_>, _>>()?;
            let envelope = Envelope::new(Some(from), recipients).map_err(|_| envelope_failure())?;
            let result = tokio::time::timeout(
                self.send_timeout(),
                transport.send_raw(&envelope, &request.eml),
            )
            .await;
            match result {
                Err(_) => Err(SmtpFailure {
                    code: None,
                    class: "smtp_timeout",
                    delivery_unknown: true,
                }),
                Ok(Ok(_)) => Ok(()),
                Ok(Err(err)) => Err(map_send_failure(&err)),
            }
        })
    }

    fn drop_account(&self, account_id: &AccountId) {
        let mut guard = self
            .transports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(account_id);
    }
}

fn envelope_failure() -> SmtpFailure {
    SmtpFailure {
        code: None,
        class: "smtp_envelope",
        delivery_unknown: false,
    }
}

fn map_send_failure(err: &lettre::transport::smtp::Error) -> SmtpFailure {
    if let Some(code) = err.status() {
        let code = u16::from(code);
        let class = if code == 535 {
            "smtp_auth_rejected"
        } else if (400..500).contains(&code) {
            "smtp_transient_rejected"
        } else {
            "smtp_permanent_rejected"
        };
        return SmtpFailure {
            code: Some(code),
            class,
            delivery_unknown: false,
        };
    }
    // A connect-level failure happens before any SMTP command, so the message was never accepted.
    // lettre also wraps TLS handshake failures as `Kind::Connection`; keep those out of this class.
    if !is_tls_error_chain(err) && is_pre_data_connect_failure(err) {
        return SmtpFailure {
            code: None,
            class: "smtp_network",
            delivery_unknown: false,
        };
    }
    if err.is_timeout() {
        return SmtpFailure {
            code: None,
            class: "smtp_timeout",
            delivery_unknown: true,
        };
    }
    if is_tls_error_chain(err) {
        return SmtpFailure {
            code: None,
            class: "smtp_tls",
            delivery_unknown: false,
        };
    }
    if err.is_client() {
        return SmtpFailure {
            code: None,
            class: "smtp_client",
            delivery_unknown: false,
        };
    }
    SmtpFailure {
        code: None,
        class: "smtp_network",
        delivery_unknown: true,
    }
}

fn is_pre_data_connect_failure(err: &lettre::transport::smtp::Error) -> bool {
    // shortcut: lettre 0.11.24 hides `Kind`; `Connection` is emitted only by DNS, socket, and TCP
    // connect failures (all pre-DATA). Upgrade to a typed accessor when lettre exposes one.
    err.to_string().starts_with("Connection error")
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

#[cfg(test)]
mod tests {
    use super::password_fingerprint;

    #[test]
    fn password_fingerprint_matches_equal_secrets_and_never_exposes_the_plaintext() {
        let first = password_fingerprint("smtp-secret");
        assert_eq!(first, password_fingerprint("smtp-secret"));
        assert_ne!(first, password_fingerprint("other-secret"));
        assert_ne!(first, "smtp-secret");
        assert_eq!(first.len(), 64);
    }
}
