//! Pure toast eligibility gate kept independent of IMAP and SQLite so every suppression rule
//! is unit-testable.

use crate::domain::StandardFolder;

/// Notification mute flags read from SQLite once at the start of a sync cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationSettings {
    pub global_enabled: bool,
    pub account_enabled: bool,
    pub initial_sync_completed: bool,
}

impl NotificationSettings {
    /// Settings that never notify (missing account, read failure, or initial sync).
    pub const SUPPRESSED: Self = Self {
        global_enabled: false,
        account_enabled: false,
        initial_sync_completed: false,
    };

    pub fn gate(&self) -> NotificationGate {
        NotificationGate {
            global_enabled: self.global_enabled,
            account_enabled: self.account_enabled,
            initial_sync_completed: self.initial_sync_completed,
        }
    }
}

/// Folder and mute gate resolved once per cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationGate {
    pub global_enabled: bool,
    pub account_enabled: bool,
    pub initial_sync_completed: bool,
}

impl NotificationGate {
    /// Inbox only, never a `UIDVALIDITY` reset fetch, and requires completed initial sync + both mutes.
    pub fn allows(&self, folder: StandardFolder, resync: bool) -> bool {
        self.global_enabled
            && self.account_enabled
            && self.initial_sync_completed
            && !resync
            && folder == StandardFolder::Inbox
    }

    /// A message is eligible only when it carries a non-empty `rfc_message_id` never seen before.
    pub fn eligible(&self, rfc_message_id: Option<&str>, seen: bool) -> bool {
        !seen
            && rfc_message_id
                .map(str::trim)
                .is_some_and(|id| !id.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::{NotificationGate, NotificationSettings};
    use crate::domain::StandardFolder;

    const ALLOW: NotificationGate = NotificationGate {
        global_enabled: true,
        account_enabled: true,
        initial_sync_completed: true,
    };

    fn enabled_settings() -> NotificationSettings {
        NotificationSettings {
            global_enabled: true,
            account_enabled: true,
            initial_sync_completed: true,
        }
    }

    #[test]
    fn inbox_after_initial_sync_with_both_mutes_on_allows() {
        assert!(ALLOW.allows(StandardFolder::Inbox, false));
    }

    #[test]
    fn every_suppression_rule_blocks_independently() {
        assert!(!ALLOW.allows(StandardFolder::Junk, false));
        assert!(!ALLOW.allows(StandardFolder::Archive, false));
        assert!(!ALLOW.allows(StandardFolder::Trash, false));
        assert!(!ALLOW.allows(StandardFolder::Sent, false));
        assert!(!ALLOW.allows(StandardFolder::Drafts, false));
        assert!(!ALLOW.allows(StandardFolder::Inbox, true));
        assert!(
            !NotificationSettings {
                initial_sync_completed: false,
                ..enabled_settings()
            }
            .gate()
            .allows(StandardFolder::Inbox, false)
        );
        assert!(
            !NotificationSettings {
                global_enabled: false,
                ..enabled_settings()
            }
            .gate()
            .allows(StandardFolder::Inbox, false)
        );
        assert!(
            !NotificationSettings {
                account_enabled: false,
                ..enabled_settings()
            }
            .gate()
            .allows(StandardFolder::Inbox, false)
        );
    }

    #[test]
    fn eligible_requires_an_unseen_non_empty_rfc_id() {
        assert!(ALLOW.eligible(Some("<a@example.com>"), false));
        assert!(!ALLOW.eligible(Some("<a@example.com>"), true));
        assert!(!ALLOW.eligible(None, false));
        assert!(!ALLOW.eligible(Some(""), false));
        assert!(!ALLOW.eligible(Some("   "), false));
    }
}
