//! Onboarding failure view model: mapped causes, modal kinds, and edit routes.

use mail_core::domain::{AddAccountRequest, ProviderKind, validate_host};
use mail_core::error::CoreError;
use mail_core::service::SetupProtocol;

/// One-word cause shown on a failed row or save alert.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupCause {
    Email,
    Password,
    Tls,
    Server,
    Save,
}

impl SetupCause {
    /// Visible one-word cause. Never a Rust variant or raw error.
    pub fn word(self) -> &'static str {
        match self {
            Self::Email => "Email",
            Self::Password => "Password",
            Self::Tls => "TLS",
            Self::Server => "Server",
            Self::Save => "Save",
        }
    }
}

/// Where a failure happened.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStage {
    Local,
    Imap,
    Smtp,
    Save,
}

/// A field that can be focused to fix a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupField {
    Email,
    Password,
    ImapHost,
    SmtpHost,
    ImapPort,
    SmtpPort,
    ImapTls,
    SmtpTls,
    ImapUsername,
    SmtpUsername,
    ImapPassword,
    SmtpPassword,
}

impl SetupField {
    /// Returns `true` for the Custom sub-state fields owned by the Provider step.
    pub fn is_custom_server_field(self) -> bool {
        !matches!(self, Self::Email | Self::Password)
    }

    /// The password field that supplied `protocol`'s value.
    pub fn password_for(protocol: SetupProtocol, source: PasswordSource) -> Self {
        match (protocol, source) {
            (_, PasswordSource::Primary) => Self::Password,
            (SetupProtocol::Imap, PasswordSource::Override) => Self::ImapPassword,
            (SetupProtocol::Smtp, PasswordSource::Override) => Self::SmtpPassword,
        }
    }
}

/// Whether a protocol password came from the step 3 fallback or an Advanced override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSource {
    Primary,
    Override,
}

/// Stable failure-copy keys. The copy module owns the sentences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureMessage {
    ICloudAuth,
    GmailAuth,
    FastmailAuth,
    CustomAuth,
    SmtpOnlyAuth,
    Tls,
    Unreachable { host: String },
    Timeout,
    CredentialSave,
    DeviceSave,
    EmailValidation,
    PasswordValidation,
    ImapPasswordValidation,
    SmtpPasswordValidation,
    DuplicateAccount,
    ServerValidation(SetupField),
}

/// Depth-1 help modal variant for a probe failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    Password(ProviderKind),
    Error,
}

/// Primary action a failure leaves available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailurePrimary {
    Retry,
    RetrySave,
}

/// Primary and quiet auxiliary actions for a failure view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureAction {
    pub primary: FailurePrimary,
    pub edit: Option<SetupField>,
}

/// Complete mapped failure view consumed by the onboarding views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFailureView {
    pub cause: SetupCause,
    pub stage: SetupStage,
    pub provider: ProviderKind,
    pub host: Option<String>,
    pub field: Option<SetupField>,
    pub modal: ModalKind,
    pub action: FailureAction,
    pub message: FailureMessage,
}

/// Save layer named by the save-failure modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveLayer {
    Credentials,
    Device,
}

/// One persistence failure: rows stay verified and the save can be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFailureView {
    pub layer: SaveLayer,
    pub rows_to_fail: Vec<SetupProtocol>,
    pub message: FailureMessage,
    pub primary: FailurePrimary,
}

/// Classified `add_account` failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveFailure {
    /// Persistence failed before the Account committed.
    Layer(SaveFailureView),
    /// Internal re-verification failed; the listed rows become failed.
    Reverify {
        rows: Vec<SetupProtocol>,
        views: Vec<SetupFailureView>,
    },
    /// Final local gate failed; route to the field.
    Field(SetupField, FailureMessage),
}

fn protocol_stage(protocol: SetupProtocol) -> SetupStage {
    match protocol {
        SetupProtocol::Imap => SetupStage::Imap,
        SetupProtocol::Smtp => SetupStage::Smtp,
    }
}

fn protocol_host(req: &AddAccountRequest, protocol: SetupProtocol) -> String {
    match protocol {
        SetupProtocol::Imap => req.imap_host.trim().to_owned(),
        SetupProtocol::Smtp => req.smtp_host.trim().to_owned(),
    }
}

fn auth_message(
    provider: ProviderKind,
    protocol: SetupProtocol,
    other_verified: bool,
) -> FailureMessage {
    if protocol == SetupProtocol::Smtp && other_verified {
        return FailureMessage::SmtpOnlyAuth;
    }
    match provider {
        ProviderKind::ICloud => FailureMessage::ICloudAuth,
        ProviderKind::Gmail => FailureMessage::GmailAuth,
        ProviderKind::Fastmail => FailureMessage::FastmailAuth,
        ProviderKind::Custom => FailureMessage::CustomAuth,
    }
}

/// Maps one protocol test error to the non-technical failure view.
///
/// The caller supplies the password source because only the session knows whether an Advanced
/// override supplied that protocol's value.
pub fn classify_test_failure(
    error: &CoreError,
    protocol: SetupProtocol,
    req: &AddAccountRequest,
    other_verified: bool,
    password_source: PasswordSource,
) -> SetupFailureView {
    let provider = req.provider_kind;
    let host = protocol_host(req, protocol);
    let stage = protocol_stage(protocol);
    let cause = |cause: SetupCause,
                 message: FailureMessage,
                 modal: ModalKind,
                 edit: Option<SetupField>| SetupFailureView {
        cause,
        stage,
        provider,
        host: Some(host.clone()),
        field: edit,
        modal,
        action: FailureAction {
            primary: FailurePrimary::Retry,
            edit,
        },
        message,
    };

    match error {
        CoreError::AuthRejected { .. } => cause(
            SetupCause::Password,
            auth_message(provider, protocol, other_verified),
            ModalKind::Password(provider),
            Some(SetupField::password_for(protocol, password_source)),
        ),
        CoreError::TlsError { .. } => {
            let edit = (provider == ProviderKind::Custom).then_some(match protocol {
                SetupProtocol::Imap => SetupField::ImapTls,
                SetupProtocol::Smtp => SetupField::SmtpTls,
            });
            cause(SetupCause::Tls, FailureMessage::Tls, ModalKind::Error, edit)
        }
        CoreError::ConnectionFailed { reason, .. } if *reason == "timeout" => cause(
            SetupCause::Server,
            FailureMessage::Timeout,
            ModalKind::Error,
            None,
        ),
        CoreError::ConnectionFailed { .. } => {
            let edit = (provider == ProviderKind::Custom).then_some(match protocol {
                SetupProtocol::Imap => SetupField::ImapHost,
                SetupProtocol::Smtp => SetupField::SmtpHost,
            });
            cause(
                SetupCause::Server,
                FailureMessage::Unreachable { host: host.clone() },
                ModalKind::Error,
                edit,
            )
        }
        _ => cause(
            SetupCause::Server,
            FailureMessage::Unreachable { host: host.clone() },
            ModalKind::Error,
            None,
        ),
    }
}

/// Classifies an `add_account` failure into a save-layer view, failed rows, or a field route.
pub fn classify_save_failure(
    error: &CoreError,
    req: &AddAccountRequest,
    imap_source: PasswordSource,
    smtp_source: PasswordSource,
) -> SaveFailure {
    let layer = |layer: SaveLayer, message: FailureMessage| {
        SaveFailure::Layer(SaveFailureView {
            layer,
            rows_to_fail: Vec::new(),
            message,
            primary: FailurePrimary::RetrySave,
        })
    };

    match error {
        CoreError::Credentials { .. } | CoreError::MissingCredentials { .. } => {
            layer(SaveLayer::Credentials, FailureMessage::CredentialSave)
        }
        CoreError::Storage { .. }
        | CoreError::Io { .. }
        | CoreError::PathRejected { .. }
        | CoreError::Runtime { .. } => layer(SaveLayer::Device, FailureMessage::DeviceSave),
        CoreError::Validation(_) => match classify_validation_error(error, req) {
            Some((field, message)) => SaveFailure::Field(field, message),
            None => layer(SaveLayer::Device, FailureMessage::DeviceSave),
        },
        CoreError::AuthRejected { host, .. }
        | CoreError::TlsError { host, .. }
        | CoreError::ConnectionFailed { host, .. } => {
            let imap_matches = host.eq_ignore_ascii_case(req.imap_host.trim());
            let smtp_matches = host.eq_ignore_ascii_case(req.smtp_host.trim());
            match (imap_matches, smtp_matches) {
                (true, false) => SaveFailure::Reverify {
                    rows: vec![SetupProtocol::Imap],
                    views: vec![classify_test_failure(
                        error,
                        SetupProtocol::Imap,
                        req,
                        true,
                        imap_source,
                    )],
                },
                (false, true) => SaveFailure::Reverify {
                    rows: vec![SetupProtocol::Smtp],
                    views: vec![classify_test_failure(
                        error,
                        SetupProtocol::Smtp,
                        req,
                        true,
                        smtp_source,
                    )],
                },
                _ => {
                    // Ambiguous host: fail both rows and hide the edit route.
                    let mut imap =
                        classify_test_failure(error, SetupProtocol::Imap, req, false, imap_source);
                    let mut smtp =
                        classify_test_failure(error, SetupProtocol::Smtp, req, false, smtp_source);
                    imap.action.edit = None;
                    imap.field = None;
                    smtp.action.edit = None;
                    smtp.field = None;
                    SaveFailure::Reverify {
                        rows: vec![SetupProtocol::Imap, SetupProtocol::Smtp],
                        views: vec![imap, smtp],
                    }
                }
            }
        }
        _ => layer(SaveLayer::Device, FailureMessage::DeviceSave),
    }
}

/// Maps a known core validation string to a field and copy key.
///
/// Unknown strings return `None` and never reach view copy.
pub fn classify_validation_error(
    error: &CoreError,
    req: &AddAccountRequest,
) -> Option<(SetupField, FailureMessage)> {
    let CoreError::Validation(message) = error else {
        return None;
    };
    match *message {
        "Invalid From email address" | "Name is required" => {
            Some((SetupField::Email, FailureMessage::EmailValidation))
        }
        "Invalid server host" => {
            if validate_host(req.imap_host.trim()).is_err() {
                Some((
                    SetupField::ImapHost,
                    FailureMessage::ServerValidation(SetupField::ImapHost),
                ))
            } else {
                Some((
                    SetupField::SmtpHost,
                    FailureMessage::ServerValidation(SetupField::SmtpHost),
                ))
            }
        }
        "Invalid IMAP port" => Some((
            SetupField::ImapPort,
            FailureMessage::ServerValidation(SetupField::ImapPort),
        )),
        "Invalid SMTP port" => Some((
            SetupField::SmtpPort,
            FailureMessage::ServerValidation(SetupField::SmtpPort),
        )),
        "IMAP username is required" => Some((
            SetupField::ImapUsername,
            FailureMessage::ServerValidation(SetupField::ImapUsername),
        )),
        "SMTP username is required" => Some((
            SetupField::SmtpUsername,
            FailureMessage::ServerValidation(SetupField::SmtpUsername),
        )),
        "Password is required"
        | "Password contains invalid control characters"
        | "Password exceeds 1000 UTF-16 code units" => {
            Some((SetupField::Password, FailureMessage::PasswordValidation))
        }
        // The 6-1 iCloud domain relaxation retires this string; a stale build still maps safely.
        "iCloud SMTP username must end with @icloud.com" => {
            Some((SetupField::Email, FailureMessage::EmailValidation))
        }
        _ => None,
    }
}
