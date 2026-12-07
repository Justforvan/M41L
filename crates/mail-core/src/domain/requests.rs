//! Account onboarding, connection update, and preference mutation request types and validators.

use std::fmt;

use rustls::pki_types::ServerName;

use super::{
    AccountId, AccountSummary, ProviderKind, REDACTED, RedactedCount, SenderIdentityId,
    StandardFolder, SyncInterval, TlsMode, redacted_opt,
};
use crate::credentials::SecretString;
use crate::error::CoreError;

/// Request payload for onboarding and verifying a new IMAP/SMTP account.
#[derive(Clone)]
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

impl fmt::Debug for AddAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            provider_kind,
            display_name: _,
            from_email: _,
            imap_host: _,
            imap_port,
            imap_tls_mode,
            imap_username: _,
            imap_password,
            smtp_host: _,
            smtp_port,
            smtp_tls_mode,
            smtp_username: _,
            smtp_password,
        } = self;
        f.debug_struct("AddAccountRequest")
            .field("provider_kind", provider_kind)
            .field("display_name", &REDACTED)
            .field("from_email", &REDACTED)
            .field("imap_host", &REDACTED)
            .field("imap_port", imap_port)
            .field("imap_tls_mode", imap_tls_mode)
            .field("imap_username", &REDACTED)
            .field("imap_password", imap_password)
            .field("smtp_host", &REDACTED)
            .field("smtp_port", smtp_port)
            .field("smtp_tls_mode", smtp_tls_mode)
            .field("smtp_username", &REDACTED)
            .field("smtp_password", smtp_password)
            .finish()
    }
}

/// Request payload for verifying and updating an existing account's connection settings.
#[derive(Clone)]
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

impl fmt::Debug for UpdateAccountConnectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            account_id,
            provider_kind,
            display_name: _,
            imap_host: _,
            imap_port,
            imap_tls_mode,
            imap_username: _,
            imap_password,
            smtp_host: _,
            smtp_port,
            smtp_tls_mode,
            smtp_username: _,
            smtp_password,
        } = self;
        f.debug_struct("UpdateAccountConnectionRequest")
            .field("account_id", account_id)
            .field("provider_kind", provider_kind)
            .field("display_name", &REDACTED)
            .field("imap_host", &REDACTED)
            .field("imap_port", imap_port)
            .field("imap_tls_mode", imap_tls_mode)
            .field("imap_username", &REDACTED)
            .field("imap_password", imap_password)
            .field("smtp_host", &REDACTED)
            .field("smtp_port", smtp_port)
            .field("smtp_tls_mode", smtp_tls_mode)
            .field("smtp_username", &REDACTED)
            .field("smtp_password", smtp_password)
            .finish()
    }
}

/// Offline preference mutations applied atomically to an account.
#[derive(Clone, PartialEq, Eq)]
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

impl fmt::Debug for AccountPreferenceUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddSenderIdentity {
                display_name: _,
                email_address: _,
            } => f
                .debug_struct("AddSenderIdentity")
                .field("display_name", &REDACTED)
                .field("email_address", &REDACTED)
                .finish(),
            Self::SetDefaultSenderIdentity { identity_id } => f
                .debug_struct("SetDefaultSenderIdentity")
                .field("identity_id", identity_id)
                .finish(),
            Self::DeleteSenderIdentity {
                identity_id,
                promote_default_to,
            } => f
                .debug_struct("DeleteSenderIdentity")
                .field("identity_id", identity_id)
                .field("promote_default_to", promote_default_to)
                .finish(),
            Self::SetSyncInterval { sync_interval } => f
                .debug_struct("SetSyncInterval")
                .field("sync_interval", sync_interval)
                .finish(),
            Self::SetNotificationsEnabled { enabled } => f
                .debug_struct("SetNotificationsEnabled")
                .field("enabled", enabled)
                .finish(),
            Self::SetFolderMapping {
                standard_folder,
                remote_folder_name,
            } => f
                .debug_struct("SetFolderMapping")
                .field("standard_folder", standard_folder)
                .field("remote_folder_name", &redacted_opt(remote_folder_name))
                .finish(),
        }
    }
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
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ValidatedRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

impl fmt::Debug for ValidatedRecipients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { to, cc, bcc } = self;
        f.debug_struct("ValidatedRecipients")
            .field("to", &RedactedCount(to.len()))
            .field("cc", &RedactedCount(cc.len()))
            .field("bcc", &RedactedCount(bcc.len()))
            .finish()
    }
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

    Ok(())
}

/// Validates all fields of an `AddAccountRequest` before any network, keyring, or DB work.
pub fn validate_account_request(req: &AddAccountRequest) -> Result<(), CoreError> {
    validate_sender_identity_input(&req.display_name, &req.from_email)?;
    validate_connection_endpoints(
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

/// Builds the default Sender Identity display name from a login email's local part.
///
/// Drops everything from the first `+`, splits on `.`, `_`, and `-`, and uppercases tokens of
/// two or more characters. A local part with no ASCII letters is kept verbatim.
pub fn derive_display_name(email: &str) -> String {
    let trimmed = email.trim();
    let original_local = trimmed.split('@').next().unwrap_or("");
    let token_source = original_local.split('+').next().unwrap_or("");

    let mut name = token_source
        .split(['.', '_', '-'])
        .filter(|token| !token.is_empty())
        .map(|token| {
            let mut chars = token.chars();
            match chars.next() {
                Some(_) if chars.as_str().is_empty() => token.to_owned(),
                Some(first) => {
                    let mut out = String::new();
                    out.push(first.to_ascii_uppercase());
                    out.extend(chars);
                    out
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    if !name.chars().any(|c| c.is_ascii_alphabetic()) {
        name = original_local.to_owned();
    }
    name
}

/// Returns the `(display_name, from_email)` pair for a login email's default Sender Identity.
pub fn derive_sender_identity(email: &str) -> (String, String) {
    (derive_display_name(email), email.trim().to_owned())
}

/// Duplicate-account comparison key: trimmed and ASCII lowercased.
pub fn normalize_account_address(address: &str) -> String {
    address.trim().to_ascii_lowercase()
}

/// Returns `true` when `email` matches an existing Account's IMAP or SMTP login.
///
/// Sender Identities are deliberately excluded: an identity is not an Account login.
pub fn is_duplicate_account(email: &str, accounts: &[AccountSummary]) -> bool {
    let candidate = normalize_account_address(email);
    accounts.iter().any(|account| {
        normalize_account_address(&account.imap_username) == candidate
            || normalize_account_address(&account.smtp_username) == candidate
    })
}

/// Advisory hint for a valid consumer-domain address hosted by a different known preset.
///
/// Never blocks, marks a field invalid, or changes the provider by itself.
pub fn consumer_domain_hint(email: &str) -> Option<ProviderKind> {
    let trimmed = email.trim();
    if validate_email_address(trimmed).is_err() {
        return None;
    }
    let domain = trimmed.split('@').next_back()?.to_ascii_lowercase();
    match domain.as_str() {
        "icloud.com" => Some(ProviderKind::ICloud),
        "fastmail.com" => Some(ProviderKind::Fastmail),
        "gmail.com" => Some(ProviderKind::Gmail),
        _ => None,
    }
}
