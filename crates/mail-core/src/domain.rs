//! Core domain primitives for M41L.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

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
}

/// Canonical local folders rendered by M41L.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StandardFolder {
    Inbox,
    Sent,
    Drafts,
    Archive,
    Trash,
    Junk,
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
}

/// Initial UI state projection read cleanly from local SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub settings: AppSettings,
    pub accounts: Vec<AccountSummary>,
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde::de::IntoDeserializer;
    use serde::de::value::Error as DeError;

    use super::{AccountId, SenderIdentityId};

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
}
