//! Core domain primitives for M41L.

mod requests;
#[cfg(test)]
mod tests;

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub(crate) const REDACTED: &str = "[REDACTED]";

pub(crate) fn redacted_opt<T>(value: &Option<T>) -> Option<&'static str> {
    value.as_ref().map(|_| REDACTED)
}

pub(crate) struct RedactedCount(pub(crate) usize);

impl fmt::Debug for RedactedCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED] (len={})", self.0)
    }
}

pub use requests::{
    AccountPreferenceUpdate, AddAccountRequest, UpdateAccountConnectionRequest,
    ValidatedRecipients, consumer_domain_hint, derive_display_name, derive_sender_identity,
    is_duplicate_account, normalize_account_address, parse_recipient_lists,
    validate_account_request, validate_email_address, validate_host,
    validate_sender_identity_input, validate_update_account_connection_request,
};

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

define_uuid_id!(
    /// Stable UUIDv7 identifier minted by `mail-ui` for a local draft.
    DraftId,
    "invalid draft_id UUID"
);

define_uuid_id!(
    /// Stable UUIDv7 identifier for one durable outbox item.
    OutboxId,
    "invalid outbox_id UUID"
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
    /// All six canonical local folders in display order.
    pub const ALL: [Self; 6] = [
        Self::Inbox,
        Self::Sent,
        Self::Drafts,
        Self::Archive,
        Self::Trash,
        Self::Junk,
    ];

    /// Primary (non-disposal) folders above the dropdown hairline.
    pub const PRIMARY_FOLDERS: [Self; 4] = [Self::Inbox, Self::Sent, Self::Drafts, Self::Archive];

    /// Disposal folders below the dropdown hairline.
    pub const DISPOSAL_FOLDERS: [Self; 2] = [Self::Trash, Self::Junk];

    /// The five remote IMAP folders synced in v1 (remote `Drafts` is never synced).
    pub const REMOTE_SYNC_FOLDERS: [Self; 5] = [
        Self::Inbox,
        Self::Sent,
        Self::Archive,
        Self::Trash,
        Self::Junk,
    ];

    /// The four user-remappable folders (`Inbox` is fixed to `"INBOX"`).
    pub const REMAPPABLE_FOLDERS: [Self; 4] = [Self::Sent, Self::Archive, Self::Trash, Self::Junk];

    /// Returns `true` for disposal folders (`Trash`, `Junk`) whose thread aggregates stay isolated.
    pub const fn is_disposal(self) -> bool {
        matches!(self, Self::Trash | Self::Junk)
    }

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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderMapping {
    pub account_id: AccountId,
    pub standard_folder: StandardFolder,
    pub remote_folder_name: String,
    pub source: FolderMappingSource,
}

impl fmt::Debug for FolderMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            account_id,
            standard_folder,
            remote_folder_name: _,
            source,
        } = self;
        f.debug_struct("FolderMapping")
            .field("account_id", account_id)
            .field("standard_folder", standard_folder)
            .field("remote_folder_name", &REDACTED)
            .field("source", source)
            .finish()
    }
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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderIdentity {
    pub identity_id: SenderIdentityId,
    pub account_id: AccountId,
    pub display_name: String,
    pub email_address: String,
    pub is_default: bool,
}

impl fmt::Debug for SenderIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            identity_id,
            account_id,
            display_name: _,
            email_address: _,
            is_default,
        } = self;
        f.debug_struct("SenderIdentity")
            .field("identity_id", identity_id)
            .field("account_id", account_id)
            .field("display_name", &REDACTED)
            .field("email_address", &REDACTED)
            .field("is_default", is_default)
            .finish()
    }
}

/// Account projection loaded into the UI snapshot.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub initial_sync_completed: bool,
}

impl fmt::Debug for AccountSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            account_id,
            display_name: _,
            provider_kind,
            imap_host: _,
            imap_port,
            imap_tls_mode,
            imap_username: _,
            smtp_host: _,
            smtp_port,
            smtp_tls_mode,
            smtp_username: _,
            auto_saves_sent,
            envelope_from_mode,
            sync_interval,
            notifications_enabled,
            sender_identities,
            folder_mappings,
            remote_folders,
            initial_sync_completed,
        } = self;
        f.debug_struct("AccountSummary")
            .field("account_id", account_id)
            .field("display_name", &REDACTED)
            .field("provider_kind", provider_kind)
            .field("imap_host", &REDACTED)
            .field("imap_port", imap_port)
            .field("imap_tls_mode", imap_tls_mode)
            .field("imap_username", &REDACTED)
            .field("smtp_host", &REDACTED)
            .field("smtp_port", smtp_port)
            .field("smtp_tls_mode", smtp_tls_mode)
            .field("smtp_username", &REDACTED)
            .field("auto_saves_sent", auto_saves_sent)
            .field("envelope_from_mode", envelope_from_mode)
            .field("sync_interval", sync_interval)
            .field("notifications_enabled", notifications_enabled)
            .field("sender_identities", sender_identities)
            .field("folder_mappings", folder_mappings)
            .field("remote_folders", &RedactedCount(remote_folders.len()))
            .field("initial_sync_completed", initial_sync_completed)
            .finish()
    }
}

/// Mailbox scope selecting either unified `All Mailboxes` or a single account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MailboxScope {
    AllMailboxes,
    Account(AccountId),
}

/// Paginated local-only thread-list query executed strictly against `ReadPool`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadListQuery {
    pub scope: MailboxScope,
    pub folder: StandardFolder,
    pub unread_only: bool,
    pub starred_only: bool,
    pub search_query: Option<String>,
    pub offset: u64,
    pub limit: u64,
}

impl fmt::Debug for ThreadListQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            scope,
            folder,
            unread_only,
            starred_only,
            search_query,
            offset,
            limit,
        } = self;
        f.debug_struct("ThreadListQuery")
            .field("scope", scope)
            .field("folder", folder)
            .field("unread_only", unread_only)
            .field("starred_only", starred_only)
            .field("search_query", &redacted_opt(search_query))
            .field("offset", offset)
            .field("limit", limit)
            .finish()
    }
}

/// Flat 2-line thread projection row returned by `CoreHandle::list_threads_page`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadListRow {
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub account_display_name: String,
    pub sender_name: String,
    pub sender_address: String,
    pub subject: String,
    pub snippet: String,
    pub latest_message_at: String,
    pub latest_message_at_ms: i64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub message_count: u64,
}

impl fmt::Debug for ThreadListRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            thread_id,
            account_id,
            account_display_name: _,
            sender_name: _,
            sender_address: _,
            subject: _,
            snippet: _,
            latest_message_at,
            latest_message_at_ms,
            is_unread,
            is_starred,
            has_attachments,
            message_count,
        } = self;
        f.debug_struct("ThreadListRow")
            .field("thread_id", thread_id)
            .field("account_id", account_id)
            .field("account_display_name", &REDACTED)
            .field("sender_name", &REDACTED)
            .field("sender_address", &REDACTED)
            .field("subject", &REDACTED)
            .field("snippet", &REDACTED)
            .field("latest_message_at", latest_message_at)
            .field("latest_message_at_ms", latest_message_at_ms)
            .field("is_unread", is_unread)
            .field("is_starred", is_starred)
            .field("has_attachments", has_attachments)
            .field("message_count", message_count)
            .finish()
    }
}

/// Virtualized thread slice returned by `CoreHandle::list_threads_page`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadListPage {
    pub total_count: u64,
    pub unread_count: u64,
    pub offset: u64,
    pub rows: Vec<ThreadListRow>,
}

/// Thread counts across all six canonical local folders for a `MailboxScope`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderCounts {
    pub inbox: u64,
    pub sent: u64,
    pub drafts: u64,
    pub archive: u64,
    pub trash: u64,
    pub junk: u64,
}

impl FolderCounts {
    pub const fn count_for(&self, folder: StandardFolder) -> u64 {
        match folder {
            StandardFolder::Inbox => self.inbox,
            StandardFolder::Sent => self.sent,
            StandardFolder::Drafts => self.drafts,
            StandardFolder::Archive => self.archive,
            StandardFolder::Trash => self.trash,
            StandardFolder::Junk => self.junk,
        }
    }
}

/// Per-account `Inbox` unread thread count displayed in the Account Avatar Popover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUnreadCount {
    pub account_id: AccountId,
    pub unread_threads: u64,
}

/// Initial UI state projection read cleanly from local SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub settings: AppSettings,
    pub accounts: Vec<AccountSummary>,
    /// Non-Sent outbox rows, oldest first; the banner renders the first Failed/Uncertain item.
    pub outbox_items: Vec<OutboxItem>,
}

/// Read-only inspection summary of unsent local data that would be lost by removing an account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRemovalInspection {
    pub account_id: AccountId,
    pub display_name: String,
    pub unsent_drafts_count: u64,
    pub pending_outbox_count: u64,
}

impl fmt::Debug for AccountRemovalInspection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            account_id,
            display_name: _,
            unsent_drafts_count,
            pending_outbox_count,
        } = self;
        f.debug_struct("AccountRemovalInspection")
            .field("account_id", account_id)
            .field("display_name", &REDACTED)
            .field("unsent_drafts_count", unsent_drafts_count)
            .field("pending_outbox_count", pending_outbox_count)
            .finish()
    }
}

/// Scoped optimistic thread triage actions executed locally and queued for remote replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadTriageAction {
    ArchiveThreadInboxOnly,
    MoveToTrash,
    MarkNotJunk,
    SetRead(bool),
    SetStarred(bool),
    ExpungeFromTrash,
}

/// Durable remote IMAP replay operation type persisted in `pending_ops`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PendingOpType {
    Archive,
    MoveToTrash,
    MarkNotJunk,
    SetRead,
    SetStarred,
    Expunge,
    AppendToSent,
}

impl PendingOpType {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::MoveToTrash => "move_to_trash",
            Self::MarkNotJunk => "mark_not_junk",
            Self::SetRead => "set_read",
            Self::SetStarred => "set_starred",
            Self::Expunge => "expunge",
            Self::AppendToSent => "append_to_sent",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "archive" => Ok(Self::Archive),
            "move_to_trash" => Ok(Self::MoveToTrash),
            "mark_not_junk" => Ok(Self::MarkNotJunk),
            "set_read" => Ok(Self::SetRead),
            "set_starred" => Ok(Self::SetStarred),
            "expunge" => Ok(Self::Expunge),
            "append_to_sent" => Ok(Self::AppendToSent),
            _ => Err("unknown pending_op_type"),
        }
    }
}

/// Summary returned by `CoreHandle::triage_thread`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageOutcome {
    pub affected_messages: u64,
    pub enqueued_ops: u64,
}

/// Local caching state of a message body projected for the reading view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageBodyState {
    Cached,
    HeadersOnly,
}

impl MessageBodyState {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::Cached => "Cached",
            Self::HeadersOnly => "HeadersOnly",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "Cached" => Ok(Self::Cached),
            "HeadersOnly" => Ok(Self::HeadersOnly),
            _ => Err("unknown body_state"),
        }
    }
}

/// Local caching state of an attachment blob projected for `MessageView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachmentBlobState {
    RemoteOnly,
    Cached,
}

impl AttachmentBlobState {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::RemoteOnly => "RemoteOnly",
            Self::Cached => "Cached",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "RemoteOnly" => Ok(Self::RemoteOnly),
            "Cached" => Ok(Self::Cached),
            _ => Err("unknown blob_state"),
        }
    }
}

/// Non-inline attachment metadata projected for the focused thread reading view.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentSummary {
    pub attachment_id: AttachmentId,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub blob_state: AttachmentBlobState,
}

impl fmt::Debug for AttachmentSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            attachment_id,
            filename: _,
            mime_type,
            size_bytes,
            blob_state,
        } = self;
        f.debug_struct("AttachmentSummary")
            .field("attachment_id", attachment_id)
            .field("filename", &REDACTED)
            .field("mime_type", mime_type)
            .field("size_bytes", size_bytes)
            .field("blob_state", blob_state)
            .finish()
    }
}

/// One chronological message projected for the focused thread reading view.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMessageDetail {
    pub message_id: MessageId,
    pub account_id: AccountId,
    pub standard_folder: StandardFolder,
    pub from_name: String,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub received_at: String,
    pub received_at_ms: i64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub body_state: MessageBodyState,
    /// Displayable plain-text body (raw plain text, or sanitized HTML-to-plain fallback).
    pub body_plain: String,
    pub raw_plain: Option<String>,
    pub raw_html: Option<String>,
    pub attachments: Vec<AttachmentSummary>,
}

impl fmt::Debug for ThreadMessageDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            message_id,
            account_id,
            standard_folder,
            from_name: _,
            from_address: _,
            to_addresses,
            cc_addresses,
            subject: _,
            snippet: _,
            received_at,
            received_at_ms,
            is_unread,
            is_starred,
            has_attachments,
            body_state,
            body_plain: _,
            raw_plain,
            raw_html,
            attachments,
        } = self;
        f.debug_struct("ThreadMessageDetail")
            .field("message_id", message_id)
            .field("account_id", account_id)
            .field("standard_folder", standard_folder)
            .field("from_name", &REDACTED)
            .field("from_address", &REDACTED)
            .field("to_addresses", &RedactedCount(to_addresses.len()))
            .field("cc_addresses", &RedactedCount(cc_addresses.len()))
            .field("subject", &REDACTED)
            .field("snippet", &REDACTED)
            .field("received_at", received_at)
            .field("received_at_ms", received_at_ms)
            .field("is_unread", is_unread)
            .field("is_starred", is_starred)
            .field("has_attachments", has_attachments)
            .field("body_state", body_state)
            .field("body_plain", &REDACTED)
            .field("raw_plain", &redacted_opt(raw_plain))
            .field("raw_html", &redacted_opt(raw_html))
            .field("attachments", attachments)
            .finish()
    }
}

/// Chronological conversation projection loaded strictly on `ReadPool`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub account_display_name: String,
    pub subject: String,
    pub is_unread: bool,
    pub is_starred: bool,
    pub messages: Vec<ThreadMessageDetail>,
}

impl fmt::Debug for ThreadDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            thread_id,
            account_id,
            account_display_name: _,
            subject: _,
            is_unread,
            is_starred,
            messages,
        } = self;
        f.debug_struct("ThreadDetail")
            .field("thread_id", thread_id)
            .field("account_id", account_id)
            .field("account_display_name", &REDACTED)
            .field("subject", &REDACTED)
            .field("is_unread", is_unread)
            .field("is_starred", is_starred)
            .field("messages", messages)
            .finish()
    }
}

/// Local draft editor that owns a `local_drafts` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftKind {
    QuickReply,
    Composer,
}

impl DraftKind {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::QuickReply => "QuickReply",
            Self::Composer => "Composer",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "QuickReply" => Ok(Self::QuickReply),
            "Composer" => Ok(Self::Composer),
            _ => Err("unknown draft_kind"),
        }
    }
}

/// One draft attachment record persisted as escaped JSON in `local_drafts.attachments_json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftAttachment {
    pub attachment_id: AttachmentId,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub blob_path: String,
    /// Recomputed by `load_draft` from the canonical path; never persisted in JSON.
    #[serde(skip)]
    pub blob_available: bool,
}

impl fmt::Debug for DraftAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            attachment_id,
            filename: _,
            mime_type,
            size_bytes,
            blob_path: _,
            blob_available,
        } = self;
        f.debug_struct("DraftAttachment")
            .field("attachment_id", attachment_id)
            .field("filename", &REDACTED)
            .field("mime_type", mime_type)
            .field("size_bytes", size_bytes)
            .field("blob_path", &REDACTED)
            .field("blob_available", blob_available)
            .finish()
    }
}

/// Full local draft projection including headers and attachment records.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDraft {
    pub draft_id: DraftId,
    pub account_id: AccountId,
    pub thread_id: Option<ThreadId>,
    pub draft_kind: DraftKind,
    pub sender_identity_id: Option<SenderIdentityId>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: Option<String>,
    pub references_header: Option<String>,
    pub attachments: Vec<DraftAttachment>,
    pub updated_at: String,
    pub updated_at_ms: i64,
}

impl fmt::Debug for LocalDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            draft_id,
            account_id,
            thread_id,
            draft_kind,
            sender_identity_id,
            to_addrs,
            cc_addrs,
            bcc_addrs,
            subject: _,
            body_text: _,
            in_reply_to,
            references_header,
            attachments,
            updated_at,
            updated_at_ms,
        } = self;
        f.debug_struct("LocalDraft")
            .field("draft_id", draft_id)
            .field("account_id", account_id)
            .field("thread_id", thread_id)
            .field("draft_kind", draft_kind)
            .field("sender_identity_id", sender_identity_id)
            .field("to_addrs", &RedactedCount(to_addrs.len()))
            .field("cc_addrs", &RedactedCount(cc_addrs.len()))
            .field("bcc_addrs", &RedactedCount(bcc_addrs.len()))
            .field("subject", &REDACTED)
            .field("body_text", &REDACTED)
            .field("in_reply_to", &redacted_opt(in_reply_to))
            .field("references_header", &redacted_opt(references_header))
            .field("attachments", attachments)
            .field("updated_at", updated_at)
            .field("updated_at_ms", updated_at_ms)
            .finish()
    }
}

/// List projection for one local Drafts folder row.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSummary {
    pub draft_id: DraftId,
    pub account_id: AccountId,
    pub account_display_name: String,
    pub thread_id: Option<ThreadId>,
    /// Standard folder of the thread's latest message, used to scope QuickReply recovery.
    pub thread_folder: Option<StandardFolder>,
    pub draft_kind: DraftKind,
    pub subject: String,
    pub to_addrs: Vec<String>,
    pub has_attachments: bool,
    pub updated_at: String,
    pub updated_at_ms: i64,
}

impl fmt::Debug for DraftSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            draft_id,
            account_id,
            account_display_name: _,
            thread_id,
            thread_folder,
            draft_kind,
            subject: _,
            to_addrs,
            has_attachments,
            updated_at,
            updated_at_ms,
        } = self;
        f.debug_struct("DraftSummary")
            .field("draft_id", draft_id)
            .field("account_id", account_id)
            .field("account_display_name", &REDACTED)
            .field("thread_id", thread_id)
            .field("thread_folder", thread_folder)
            .field("draft_kind", draft_kind)
            .field("subject", &REDACTED)
            .field("to_addrs", &RedactedCount(to_addrs.len()))
            .field("has_attachments", has_attachments)
            .field("updated_at", updated_at)
            .field("updated_at_ms", updated_at_ms)
            .finish()
    }
}

/// Paginated local Drafts list query scoped to unified or single-account mailboxes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftListQuery {
    pub scope: MailboxScope,
    pub offset: u64,
    pub limit: u64,
}

/// Virtualized local Drafts slice returned by `CoreHandle::list_drafts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftListPage {
    pub total_count: u64,
    pub offset: u64,
    pub rows: Vec<DraftSummary>,
}

/// Seed instructions that `mail-core` turns into a new local draft row.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftPrefill {
    Compose,
    Reply {
        thread_id: ThreadId,
        source_message_id: Option<MessageId>,
    },
    ReplyAll {
        thread_id: ThreadId,
        source_message_id: Option<MessageId>,
    },
    Forward {
        thread_id: ThreadId,
        source_message_id: Option<MessageId>,
    },
    Mailto {
        to_addrs: Vec<String>,
        cc_addrs: Vec<String>,
        bcc_addrs: Vec<String>,
        subject: String,
        body_text: String,
    },
}

impl fmt::Debug for DraftPrefill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compose => f.write_str("Compose"),
            Self::Reply {
                thread_id,
                source_message_id,
            } => f
                .debug_struct("Reply")
                .field("thread_id", thread_id)
                .field("source_message_id", source_message_id)
                .finish(),
            Self::ReplyAll {
                thread_id,
                source_message_id,
            } => f
                .debug_struct("ReplyAll")
                .field("thread_id", thread_id)
                .field("source_message_id", source_message_id)
                .finish(),
            Self::Forward {
                thread_id,
                source_message_id,
            } => f
                .debug_struct("Forward")
                .field("thread_id", thread_id)
                .field("source_message_id", source_message_id)
                .finish(),
            Self::Mailto {
                to_addrs,
                cc_addrs,
                bcc_addrs,
                subject: _,
                body_text: _,
            } => f
                .debug_struct("Mailto")
                .field("to_addrs", &RedactedCount(to_addrs.len()))
                .field("cc_addrs", &RedactedCount(cc_addrs.len()))
                .field("bcc_addrs", &RedactedCount(bcc_addrs.len()))
                .field("subject", &REDACTED)
                .field("body_text", &REDACTED)
                .finish(),
        }
    }
}

/// Idempotent save payload updating only mutable draft fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveDraftRequest {
    pub draft_id: DraftId,
    pub account_id: AccountId,
    pub sender_identity_id: Option<SenderIdentityId>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub body_text: String,
}

impl fmt::Debug for SaveDraftRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            draft_id,
            account_id,
            sender_identity_id,
            to_addrs,
            cc_addrs,
            bcc_addrs,
            subject: _,
            body_text: _,
        } = self;
        f.debug_struct("SaveDraftRequest")
            .field("draft_id", draft_id)
            .field("account_id", account_id)
            .field("sender_identity_id", sender_identity_id)
            .field("to_addrs", &RedactedCount(to_addrs.len()))
            .field("cc_addrs", &RedactedCount(cc_addrs.len()))
            .field("bcc_addrs", &RedactedCount(bcc_addrs.len()))
            .field("subject", &REDACTED)
            .field("body_text", &REDACTED)
            .finish()
    }
}

/// Durable outbox item state machine (`pending -> sending -> sent | failed | uncertain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutboxState {
    Pending,
    Sending,
    Sent,
    Failed,
    Uncertain,
}

impl OutboxState {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "pending" => Ok(Self::Pending),
            "sending" => Ok(Self::Sending),
            "sent" => Ok(Self::Sent),
            "failed" => Ok(Self::Failed),
            "uncertain" => Ok(Self::Uncertain),
            _ => Err("unknown outbox_state"),
        }
    }
}

/// One attachment snapshot persisted with an outbox item in `outbox_blobs/`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxAttachment {
    pub attachment_id: AttachmentId,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub blob_path: String,
}

impl fmt::Debug for OutboxAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            attachment_id,
            filename: _,
            mime_type,
            size_bytes,
            blob_path: _,
        } = self;
        f.debug_struct("OutboxAttachment")
            .field("attachment_id", attachment_id)
            .field("filename", &REDACTED)
            .field("mime_type", mime_type)
            .field("size_bytes", size_bytes)
            .field("blob_path", &REDACTED)
            .finish()
    }
}

/// Full durable outbox row with the immutable Message-ID and snapshotted From identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxItem {
    pub outbox_id: OutboxId,
    pub account_id: AccountId,
    pub thread_id: Option<ThreadId>,
    pub sender_identity_id: Option<SenderIdentityId>,
    pub from_display_name: String,
    pub from_email: String,
    /// Normalized RFC 5322 id without angle brackets.
    pub rfc_message_id: String,
    pub subject: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub state: OutboxState,
    pub error_code: Option<u16>,
    pub error_class: Option<String>,
    pub eml_blob_path: String,
    pub attachments: Vec<OutboxAttachment>,
    pub created_at: String,
    pub created_at_ms: i64,
    pub updated_at: String,
    pub updated_at_ms: i64,
}

impl fmt::Debug for OutboxItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            outbox_id,
            account_id,
            thread_id,
            sender_identity_id,
            from_display_name: _,
            from_email: _,
            rfc_message_id: _,
            subject: _,
            to_addrs,
            cc_addrs,
            bcc_addrs,
            state,
            error_code,
            error_class,
            eml_blob_path: _,
            attachments,
            created_at,
            created_at_ms,
            updated_at,
            updated_at_ms,
        } = self;
        f.debug_struct("OutboxItem")
            .field("outbox_id", outbox_id)
            .field("account_id", account_id)
            .field("thread_id", thread_id)
            .field("sender_identity_id", sender_identity_id)
            .field("from_display_name", &REDACTED)
            .field("from_email", &REDACTED)
            .field("rfc_message_id", &REDACTED)
            .field("subject", &REDACTED)
            .field("to_addrs", &RedactedCount(to_addrs.len()))
            .field("cc_addrs", &RedactedCount(cc_addrs.len()))
            .field("bcc_addrs", &RedactedCount(bcc_addrs.len()))
            .field("state", state)
            .field("error_code", error_code)
            .field("error_class", error_class)
            .field("eml_blob_path", &REDACTED)
            .field("attachments", attachments)
            .field("created_at", created_at)
            .field("created_at_ms", created_at_ms)
            .field("updated_at", updated_at)
            .field("updated_at_ms", updated_at_ms)
            .finish()
    }
}

/// Result returned by on-demand `CoreHandle::fetch_body` after atomic persistence.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedBodyDetail {
    pub message_id: MessageId,
    pub body_state: MessageBodyState,
    /// Displayable plain-text body (raw plain text, or sanitized HTML-to-plain fallback).
    pub body_plain: String,
    pub raw_plain: Option<String>,
    pub raw_html: Option<String>,
    pub snippet: String,
    pub has_attachments: bool,
    pub attachments: Vec<AttachmentSummary>,
}

impl fmt::Debug for FetchedBodyDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            message_id,
            body_state,
            body_plain: _,
            raw_plain,
            raw_html,
            snippet: _,
            has_attachments,
            attachments,
        } = self;
        f.debug_struct("FetchedBodyDetail")
            .field("message_id", message_id)
            .field("body_state", body_state)
            .field("body_plain", &REDACTED)
            .field("raw_plain", &redacted_opt(raw_plain))
            .field("raw_html", &redacted_opt(raw_html))
            .field("snippet", &REDACTED)
            .field("has_attachments", has_attachments)
            .field("attachments", attachments)
            .finish()
    }
}
