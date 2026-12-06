//! Account onboarding, connection update, and preference mutation request types and validators.

use rustls::pki_types::ServerName;

use super::{AccountId, ProviderKind, SenderIdentityId, StandardFolder, SyncInterval, TlsMode};
use crate::credentials::SecretString;
use crate::error::CoreError;

/// Request payload for onboarding and verifying a new IMAP/SMTP account.
#[derive(Debug, Clone)]
pub struct AddAccountRequest {
    pub provider_kind: ProviderKind,
    pub display_name: String,
    pub from_email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub imap_password: SecretString,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    pub smtp_password: SecretString,
}

/// Request payload for verifying and updating an existing account's connection settings.
#[derive(Debug, Clone)]
pub struct UpdateAccountConnectionRequest {
    pub account_id: AccountId,
    pub provider_kind: ProviderKind,
    pub display_name: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub imap_password: Option<SecretString>,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    pub smtp_password: Option<SecretString>,
}

/// Offline preference mutations applied atomically to an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountPreferenceUpdate {
    AddSenderIdentity {
        display_name: String,
        email_address: String,
    },
    SetDefaultSenderIdentity {
        identity_id: SenderIdentityId,
    },
    DeleteSenderIdentity {
        identity_id: SenderIdentityId,
        promote_default_to: Option<SenderIdentityId>,
    },
    SetSyncInterval {
        sync_interval: SyncInterval,
    },
    SetNotificationsEnabled {
        enabled: bool,
    },
    SetFolderMapping {
        standard_folder: StandardFolder,
        remote_folder_name: Option<String>,
    },
}

/// Validates a bare ASCII RFC 5322 `local@domain` email address (no specials, whitespace, or CRLF).
pub fn validate_email_address(email: &str) -> Result<(), CoreError> {
    if email.is_empty()
        || email.len() > 254
        || email.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"' | '\\')
        })
    {
        return Err(CoreError::Validation("Invalid From email address"));
    }

    let mut parts = email.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(CoreError::Validation("Invalid From email address"));
    };

    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"()<>[]:,;\"\\".contains(&b))
        || domain.is_empty()
        || domain.len() > 253
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return Err(CoreError::Validation("Invalid From email address"));
    }

    if !domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) {
        return Err(CoreError::Validation("Invalid From email address"));
    }

    Ok(())
}

/// Validated recipient lists split and normalized from raw `To`/`Cc`/`Bcc` entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidatedRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

/// Splits every raw entry on comma or semicolon outside double quotes, validates each address, and
/// returns the terse `Invalid To`/`Invalid Cc`/`Invalid Bcc` class for the first failing field.
pub fn parse_recipient_lists(
    to: &[String],
    cc: &[String],
    bcc: &[String],
) -> Result<ValidatedRecipients, CoreError> {
    let to = parse_recipient_field(to, "Invalid To")?;
    let cc = parse_recipient_field(cc, "Invalid Cc")?;
    let bcc = parse_recipient_field(bcc, "Invalid Bcc")?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(CoreError::Validation("Invalid To"));
    }
    Ok(ValidatedRecipients { to, cc, bcc })
}

fn parse_recipient_field(
    values: &[String],
    invalid: &'static str,
) -> Result<Vec<String>, CoreError> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in values {
        for part in split_recipient_parts(raw) {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.matches('<').count() > 1 || trimmed.matches('>').count() > 1 {
                return Err(CoreError::Validation(invalid));
            }
            let candidate = recipient_address_token(trimmed);
            validate_email_address(candidate).map_err(|_| CoreError::Validation(invalid))?;
            if seen.insert(candidate.to_ascii_lowercase()) {
                out.push(candidate.to_owned());
            }
        }
    }
    Ok(out)
}

/// Comma and semicolon separate recipients only outside a quoted display name.
fn split_recipient_parts(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && matches!(ch, ',' | ';') {
            parts.push(&raw[start..index]);
            start = index + ch.len_utf8();
        }
    }
    parts.push(&raw[start..]);
    parts
}

/// Accepts bare addresses and `Display Name <address>` forms, returning the bare address.
fn recipient_address_token(raw: &str) -> &str {
    if let (Some(open), Some(close)) = (raw.rfind('<'), raw.rfind('>'))
        && open < close
    {
        return raw[open + 1..close].trim();
    }
    raw
}

/// Validates an IMAP/SMTP hostname or IP literal acceptable for strict TLS SNI verification.
pub fn validate_host(host: &str) -> Result<(), CoreError> {
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#'))
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return Err(CoreError::Validation("Invalid server host"));
    }

    ServerName::try_from(host).map_err(|_| CoreError::Validation("Invalid server host"))?;
    Ok(())
}

/// Validates display name and From email address for a decoupled sender identity.
pub fn validate_sender_identity_input(
    display_name: &str,
    email_address: &str,
) -> Result<(), CoreError> {
    let display_name = display_name.trim();
    if display_name.is_empty() || display_name.chars().any(char::is_control) {
        return Err(CoreError::Validation("Name is required"));
    }

    validate_email_address(email_address.trim())?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_connection_endpoints(
    provider_kind: ProviderKind,
    display_name: &str,
    imap_host: &str,
    imap_port: u16,
    imap_username: &str,
    imap_password: Option<&SecretString>,
    smtp_host: &str,
    smtp_port: u16,
    smtp_username: &str,
    smtp_password: Option<&SecretString>,
) -> Result<(), CoreError> {
    let display_name = display_name.trim();
    if display_name.is_empty() || display_name.chars().any(char::is_control) {
        return Err(CoreError::Validation("Name is required"));
    }

    validate_host(imap_host.trim())?;
    if imap_port == 0 {
        return Err(CoreError::Validation("Invalid IMAP port"));
    }

    let imap_user = imap_username.trim();
    if imap_user.is_empty() || imap_user.chars().any(char::is_control) {
        return Err(CoreError::Validation("IMAP username is required"));
    }
    if let Some(pw) = imap_password {
        pw.validate()?;
    }

    validate_host(smtp_host.trim())?;
    if smtp_port == 0 {
        return Err(CoreError::Validation("Invalid SMTP port"));
    }

    let smtp_user = smtp_username.trim();
    if smtp_user.is_empty() || smtp_user.chars().any(char::is_control) {
        return Err(CoreError::Validation("SMTP username is required"));
    }
    if let Some(pw) = smtp_password {
        pw.validate()?;
    }

    if provider_kind == ProviderKind::ICloud {
        let valid_icloud_smtp = validate_email_address(smtp_user).is_ok()
            && smtp_user.to_ascii_lowercase().ends_with("@icloud.com");
        if !valid_icloud_smtp {
            return Err(CoreError::Validation(
                "iCloud SMTP username must end with @icloud.com",
            ));
        }
    }

    Ok(())
}

/// Validates all fields of an `AddAccountRequest` before any network, keyring, or DB work.
pub fn validate_account_request(req: &AddAccountRequest) -> Result<(), CoreError> {
    validate_sender_identity_input(&req.display_name, &req.from_email)?;
    validate_connection_endpoints(
        req.provider_kind,
        &req.display_name,
        &req.imap_host,
        req.imap_port,
        &req.imap_username,
        Some(&req.imap_password),
        &req.smtp_host,
        req.smtp_port,
        &req.smtp_username,
        Some(&req.smtp_password),
    )
}

/// Validates all fields of an `UpdateAccountConnectionRequest` before any network, keyring, or DB work.
pub fn validate_update_account_connection_request(
    req: &UpdateAccountConnectionRequest,
) -> Result<(), CoreError> {
    validate_connection_endpoints(
        req.provider_kind,
        &req.display_name,
        &req.imap_host,
        req.imap_port,
        &req.imap_username,
        req.imap_password.as_ref(),
        &req.smtp_host,
        req.smtp_port,
        &req.smtp_username,
        req.smtp_password.as_ref(),
    )
}
