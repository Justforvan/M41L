//! Core domain primitives for M41L.

use std::fmt;

use rustls::pki_types::ServerName;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::credentials::SecretString;
use crate::error::CoreError;

/// Stable UUIDv7 identifier for a local mail account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct AccountId(String);

impl<'de> Deserialize<'de> for AccountId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

impl AccountId {
    /// Generates a fresh UUIDv7 account identifier.
    pub fn new_v7() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    /// Parses an existing UUID string into an `AccountId`.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        let parsed = Uuid::parse_str(raw).map_err(|_| "invalid account_id UUID")?;
        Ok(Self(parsed.to_string()))
    }

    /// Returns the canonical hyphenated lowercase UUID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable UUIDv7 identifier for a decoupled sender identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct SenderIdentityId(String);

impl<'de> Deserialize<'de> for SenderIdentityId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

impl SenderIdentityId {
    /// Generates a fresh UUIDv7 sender identity identifier.
    pub fn new_v7() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    /// Parses an existing UUID string into a `SenderIdentityId`.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        let parsed = Uuid::parse_str(raw).map_err(|_| "invalid identity_id UUID")?;
        Ok(Self(parsed.to_string()))
    }

    /// Returns the canonical hyphenated lowercase UUID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SenderIdentityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! define_uuid_id {
    ($(#[$meta:meta])* $name:ident, $err_msg:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        pub struct $name(String);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(&raw).map_err(serde::de::Error::custom)
            }
        }

        impl $name {
            /// Generates a fresh UUIDv7 identifier.
            pub fn new_v7() -> Self {
                Self(Uuid::now_v7().to_string())
            }

            /// Parses an existing UUID string.
            pub fn parse(raw: &str) -> Result<Self, &'static str> {
                let parsed = Uuid::parse_str(raw).map_err(|_| $err_msg)?;
                Ok(Self(parsed.to_string()))
            }

            /// Returns the canonical hyphenated lowercase UUID string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

define_uuid_id!(
    /// Stable UUIDv7 identifier for a per-account JWZ-lite conversation thread.
    ThreadId,
    "invalid thread_id UUID"
);

define_uuid_id!(
    /// Stable UUIDv7 identifier for a locally synced message.
    MessageId,
    "invalid message_id UUID"
);

define_uuid_id!(
    /// Stable UUIDv7 identifier for a message attachment or inline blob record.
    AttachmentId,
    "invalid attachment_id UUID"
);

/// Supported local connection preset profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderKind {
    ICloud,
    Fastmail,
    Gmail,
    Custom,
}

impl ProviderKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::ICloud => "icloud",
            Self::Fastmail => "fastmail",
            Self::Gmail => "gmail",
            Self::Custom => "custom",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "icloud" => Ok(Self::ICloud),
            "fastmail" => Ok(Self::Fastmail),
            "gmail" => Ok(Self::Gmail),
            "custom" => Ok(Self::Custom),
            _ => Err("unknown provider_kind"),
        }
    }
}

/// Mandatory encrypted TLS mode for IMAP and SMTP connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TlsMode {
    ImplicitTls,
    RequiredStartTls,
}

impl TlsMode {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::ImplicitTls => "implicit_tls",
            Self::RequiredStartTls => "required_starttls",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "implicit_tls" => Ok(Self::ImplicitTls),
            "required_starttls" => Ok(Self::RequiredStartTls),
            _ => Err("unknown tls_mode"),
        }
    }
}

/// Outbound SMTP envelope sender policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvelopeFromMode {
    SenderIdentity,
    SmtpAuthUser,
}

impl EnvelopeFromMode {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::SenderIdentity => "sender_identity",
            Self::SmtpAuthUser => "smtp_auth_user",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "sender_identity" => Ok(Self::SenderIdentity),
            "smtp_auth_user" => Ok(Self::SmtpAuthUser),
            _ => Err("unknown envelope_from_mode"),
        }
    }
}

/// Per-account background sync interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncInterval {
    Minutes1,
    Minutes5,
    Minutes15,
    Minutes30,
    Manual,
}

impl SyncInterval {
    pub const ALL: [Self; 5] = [
        Self::Minutes1,
        Self::Minutes5,
        Self::Minutes15,
        Self::Minutes30,
        Self::Manual,
    ];

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Minutes1 => "1m",
            Self::Minutes5 => "5m",
            Self::Minutes15 => "15m",
            Self::Minutes30 => "30m",
            Self::Manual => "manual",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "1m" => Ok(Self::Minutes1),
            "5m" => Ok(Self::Minutes5),
            "15m" => Ok(Self::Minutes15),
            "30m" => Ok(Self::Minutes30),
            "manual" => Ok(Self::Manual),
            _ => Err("unknown sync_interval"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Minutes1 => "1m",
            Self::Minutes5 => "5m",
            Self::Minutes15 => "15m",
            Self::Minutes30 => "30m",
            Self::Manual => "Manual",
        }
    }

    pub fn poll_duration(self) -> Option<std::time::Duration> {
        match self {
            Self::Minutes1 => Some(std::time::Duration::from_secs(60)),
            Self::Minutes5 => Some(std::time::Duration::from_secs(300)),
            Self::Minutes15 => Some(std::time::Duration::from_secs(900)),
            Self::Minutes30 => Some(std::time::Duration::from_secs(1800)),
            Self::Manual => None,
        }
    }
}

/// Canonical local folders rendered by M41L.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum StandardFolder {
    Inbox,
    Sent,
    Drafts,
    Archive,
    Trash,
    Junk,
}

impl StandardFolder {
    /// The five remote IMAP folders synced in v1 (remote `Drafts` is never synced).
    pub const REMOTE_SYNC_FOLDERS: [Self; 5] = [
        Self::Inbox,
        Self::Sent,
        Self::Archive,
        Self::Trash,
        Self::Junk,
    ];

    /// The four user-remappable folders (`Inbox` is fixed to `"INBOX"`).
    pub const REMAPPABLE_FOLDERS: [Self; 4] = [
        Self::Sent,
        Self::Archive,
        Self::Trash,
        Self::Junk,
    ];

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Archive => "archive",
            Self::Trash => "trash",
            Self::Junk => "junk",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "inbox" => Ok(Self::Inbox),
            "sent" => Ok(Self::Sent),
            "drafts" => Ok(Self::Drafts),
            "archive" => Ok(Self::Archive),
            "trash" => Ok(Self::Trash),
            "junk" => Ok(Self::Junk),
            _ => Err("unknown standard_folder"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::Sent => "Sent",
            Self::Drafts => "Drafts",
            Self::Archive => "Archive",
            Self::Trash => "Trash",
            Self::Junk => "Junk",
        }
    }
}

/// Normalizes `"INBOX"` case-insensitively to canonical `"INBOX"`, leaving other names intact.
pub fn canonical_remote_folder_name(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("INBOX") {
        String::from("INBOX")
    } else {
        raw.to_owned()
    }
}

/// Resolution precedence for `folder_mappings`: `ManualOverride > SpecialUse > PresetFallback`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FolderMappingSource {
    PresetFallback,
    SpecialUse,
    ManualOverride,
}

impl FolderMappingSource {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::ManualOverride => "manual_override",
            Self::SpecialUse => "special_use",
            Self::PresetFallback => "preset_fallback",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "manual_override" => Ok(Self::ManualOverride),
            "special_use" => Ok(Self::SpecialUse),
            "preset_fallback" => Ok(Self::PresetFallback),
            _ => Err("unknown folder_mapping_source"),
        }
    }
}

/// Resolved mapping between a local `StandardFolder` and a remote IMAP mailbox name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderMapping {
    pub account_id: AccountId,
    pub standard_folder: StandardFolder,
    pub remote_folder_name: String,
    pub source: FolderMappingSource,
}

/// High-level connectivity state reported by an `AccountWorker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncConnectivity {
    Online,
    Syncing,
    Offline,
    ManualPaused,
}

/// Per-account sync status payload carried on `RefreshSignal::SyncStatusChanged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub account_id: AccountId,
    pub connectivity: SyncConnectivity,
    pub pending_ops_count: u64,
    pub initial_sync_completed: bool,
    pub missing_credentials: bool,
}

/// Global settings singleton persisted in SQLite `app_settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub global_notifications_enabled: bool,
    pub default_account_id: Option<AccountId>,
    pub updated_at_ms: i64,
}

/// Decoupled Send-As identity attached to a configured account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderIdentity {
    pub identity_id: SenderIdentityId,
    pub account_id: AccountId,
    pub display_name: String,
    pub email_address: String,
    pub is_default: bool,
}

/// Account projection loaded into the UI snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub account_id: AccountId,
    pub display_name: String,
    pub provider_kind: ProviderKind,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    pub auto_saves_sent: bool,
    pub envelope_from_mode: EnvelopeFromMode,
    pub sync_interval: SyncInterval,
    pub notifications_enabled: bool,
    pub sender_identities: Vec<SenderIdentity>,
    pub folder_mappings: Vec<FolderMapping>,
    pub remote_folders: Vec<String>,
}

/// Initial UI state projection read cleanly from local SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub settings: AppSettings,
    pub accounts: Vec<AccountSummary>,
}

/// Read-only inspection summary of unsent local data that would be lost by removing an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRemovalInspection {
    pub account_id: AccountId,
    pub display_name: String,
    pub unsent_drafts_count: u64,
    pub pending_outbox_count: u64,
}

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
    SetFolderMapping {
        standard_folder: StandardFolder,
        remote_folder_name: Option<String>,
    },
}

/// Validates a bare ASCII RFC 5322 `local@domain` email address (no specials, whitespace, or CRLF).
pub fn validate_email_address(email: &str) -> Result<(), CoreError> {
    if email.is_empty()
        || email.len() > 254
        || email
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"' | '\\'))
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

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde::de::IntoDeserializer;
    use serde::de::value::Error as DeError;

    use super::{
        AccountId, AddAccountRequest, ProviderKind, SenderIdentityId, TlsMode,
        UpdateAccountConnectionRequest, validate_account_request, validate_email_address,
        validate_host, validate_sender_identity_input, validate_update_account_connection_request,
    };
    use crate::credentials::SecretString;
    use crate::error::CoreError;

    fn sample_icloud_request() -> AddAccountRequest {
        AddAccountRequest {
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("M41"),
            from_email: String::from("hello@m41domain.example"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: SecretString::new("app-specific-password"),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: SecretString::new("app-specific-password"),
        }
    }

    #[test]
    fn id_deserialization_validates_uuids() {
        let acct = AccountId::new_v7();
        let ident = SenderIdentityId::new_v7();

        let acct_ok: Result<AccountId, DeError> =
            AccountId::deserialize(acct.as_str().into_deserializer());
        let ident_ok: Result<SenderIdentityId, DeError> =
            SenderIdentityId::deserialize(ident.as_str().into_deserializer());
        assert_eq!(acct_ok.expect("valid acct"), acct);
        assert_eq!(ident_ok.expect("valid ident"), ident);

        let empty_acct: Result<AccountId, DeError> = AccountId::deserialize("".into_deserializer());
        let bad_acct: Result<AccountId, DeError> =
            AccountId::deserialize("not-a-uuid".into_deserializer());
        let bad_ident: Result<SenderIdentityId, DeError> =
            SenderIdentityId::deserialize("bad".into_deserializer());
        assert!(empty_acct.is_err());
        assert!(bad_acct.is_err());
        assert!(bad_ident.is_err());
    }

    #[test]
    fn icloud_smtp_username_requires_at_icloud_com() {
        let mut req = sample_icloud_request();
        assert!(validate_account_request(&req).is_ok());

        req.smtp_username = String::from("alice");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation(
                "iCloud SMTP username must end with @icloud.com"
            ))
        );

        req.smtp_username = String::from("alice@example.com");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation(
                "iCloud SMTP username must end with @icloud.com"
            ))
        );

        req.smtp_username = String::from("@icloud.com");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation(
                "iCloud SMTP username must end with @icloud.com"
            ))
        );
    }

    #[test]
    fn validates_from_email_host_port_and_passwords() {
        assert!(validate_email_address("hello@m41domain.example").is_ok());
        assert!(validate_email_address("user+tag.1@sub.m41domain.example").is_ok());
        assert!(validate_email_address("missing-at.example").is_err());
        assert!(validate_email_address("bad space@example.com").is_err());
        assert!(validate_email_address("crlf@example.com\r\n").is_err());
        assert!(validate_email_address("user@nodot").is_err());
        assert!(validate_email_address("a(b)@example.com").is_err());
        assert!(validate_email_address("a[b]@example.com").is_err());
        assert!(validate_email_address("a:b@example.com").is_err());
        assert!(validate_email_address("alíce@example.com").is_err());
        let local_65 = format!("{}@example.com", "a".repeat(65));
        assert!(validate_email_address(&local_65).is_err());
        let domain_254 = format!(
            "a@{}.{}.{}.{}.com",
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(63),
            "e".repeat(61)
        );
        assert!(validate_email_address(&domain_254).is_err());
        let total_255 = format!(
            "{}@{}.{}.{}.com",
            "a".repeat(64),
            "b".repeat(62),
            "c".repeat(62),
            "d".repeat(60)
        );
        assert_eq!(total_255.len(), 255);
        assert!(validate_email_address(&total_255).is_err());

        assert!(validate_host("imap.mail.me.com").is_ok());
        assert!(validate_host("localhost").is_ok());
        assert!(validate_host("127.0.0.1").is_ok());
        assert!(validate_host("").is_err());
        assert!(validate_host("bad host").is_err());
        assert!(validate_host("imap.example.com:993").is_err());
        assert!(validate_host("host\r\n").is_err());

        let mut req = sample_icloud_request();
        req.imap_port = 0;
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Invalid IMAP port"))
        );

        let mut req = sample_icloud_request();
        req.smtp_port = 0;
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Invalid SMTP port"))
        );

        let mut req = sample_icloud_request();
        req.from_email = String::from("bad\r\n@example.com");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Invalid From email address"))
        );

        let mut req = sample_icloud_request();
        req.imap_password = SecretString::new("🔐".repeat(501));
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation(
                "Password exceeds 1000 UTF-16 code units"
            ))
        );

        let mut req = sample_icloud_request();
        req.display_name = String::from("   ");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Name is required"))
        );

        let mut req = sample_icloud_request();
        req.display_name = String::from("Bad\r\nName");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Name is required"))
        );

        let mut req = sample_icloud_request();
        req.imap_username = String::from("  ");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("IMAP username is required"))
        );

        let mut req = sample_icloud_request();
        req.imap_username = String::from("alice\r\nLOGIN");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("IMAP username is required"))
        );

        let mut req = sample_icloud_request();
        req.provider_kind = ProviderKind::Custom;
        req.smtp_username = String::from("  ");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("SMTP username is required"))
        );

        let mut req = sample_icloud_request();
        req.provider_kind = ProviderKind::Custom;
        req.smtp_username = String::from("bob\nAUTH");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("SMTP username is required"))
        );

        let mut req = sample_icloud_request();
        req.smtp_password = SecretString::new("");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation("Password is required"))
        );

        let mut req = sample_icloud_request();
        req.smtp_password = SecretString::new("pass\0word");
        assert_eq!(
            validate_account_request(&req),
            Err(CoreError::Validation(
                "Password contains invalid control characters"
            ))
        );
    }

    #[test]
    fn validates_update_account_connection_and_sender_identity_inputs() {
        let base = UpdateAccountConnectionRequest {
            account_id: AccountId::new_v7(),
            provider_kind: ProviderKind::ICloud,
            display_name: String::from("M41"),
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice"),
            imap_password: None,
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@icloud.com"),
            smtp_password: None,
        };
        assert!(validate_update_account_connection_request(&base).is_ok());

        // Replacement password debug output must redact raw secret and validate rules.
        let mut with_pw = base.clone();
        with_pw.imap_password = Some(SecretString::new("new-secret-pw"));
        with_pw.smtp_password = Some(SecretString::new("new-secret-pw"));
        assert!(validate_update_account_connection_request(&with_pw).is_ok());
        assert!(!format!("{with_pw:?}").contains("new-secret-pw"));

        let mut bad_pw = base.clone();
        bad_pw.imap_password = Some(SecretString::new(""));
        assert_eq!(
            validate_update_account_connection_request(&bad_pw),
            Err(CoreError::Validation("Password is required"))
        );

        let mut bad_pw_ctrl = base.clone();
        bad_pw_ctrl.smtp_password = Some(SecretString::new("bad\npass"));
        assert_eq!(
            validate_update_account_connection_request(&bad_pw_ctrl),
            Err(CoreError::Validation(
                "Password contains invalid control characters"
            ))
        );

        let mut bad_pw_len = base.clone();
        bad_pw_len.imap_password = Some(SecretString::new("🔐".repeat(501)));
        assert_eq!(
            validate_update_account_connection_request(&bad_pw_len),
            Err(CoreError::Validation(
                "Password exceeds 1000 UTF-16 code units"
            ))
        );

        let mut bad_icloud = base.clone();
        bad_icloud.smtp_username = String::from("alice@custom.example");
        assert_eq!(
            validate_update_account_connection_request(&bad_icloud),
            Err(CoreError::Validation(
                "iCloud SMTP username must end with @icloud.com"
            ))
        );

        let mut bad_host = base.clone();
        bad_host.imap_host = String::from("bad host");
        assert_eq!(
            validate_update_account_connection_request(&bad_host),
            Err(CoreError::Validation("Invalid server host"))
        );

        let mut bad_port = base.clone();
        bad_port.smtp_port = 0;
        assert_eq!(
            validate_update_account_connection_request(&bad_port),
            Err(CoreError::Validation("Invalid SMTP port"))
        );

        let mut empty_name = base.clone();
        empty_name.display_name = String::from("  ");
        assert_eq!(
            validate_update_account_connection_request(&empty_name),
            Err(CoreError::Validation("Name is required"))
        );

        let mut empty_user = base;
        empty_user.imap_username = String::from("");
        assert_eq!(
            validate_update_account_connection_request(&empty_user),
            Err(CoreError::Validation("IMAP username is required"))
        );

        assert!(validate_sender_identity_input("Support", "support@m41domain.example").is_ok());
        assert_eq!(
            validate_sender_identity_input("  ", "support@m41domain.example"),
            Err(CoreError::Validation("Name is required"))
        );
        assert_eq!(
            validate_sender_identity_input("Bad\nName", "support@m41domain.example"),
            Err(CoreError::Validation("Name is required"))
        );
        assert_eq!(
            validate_sender_identity_input("Support", "not-an-email"),
            Err(CoreError::Validation("Invalid From email address"))
        );
    }
}
