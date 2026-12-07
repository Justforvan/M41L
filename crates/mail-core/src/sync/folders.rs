//! Folder discovery and deterministic `ManualOverride > SpecialUse > PresetFallback` resolution.

use std::collections::{HashMap, HashSet};

use crate::domain::{
    AccountId, FolderMapping, FolderMappingSource, ProviderKind, StandardFolder,
    canonical_remote_folder_name,
};
use crate::presets::preset_for;

/// Remote IMAP mailbox discovered via `LIST` (with optional RFC 6154 `SPECIAL-USE` attribute).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMailbox {
    pub name: String,
    pub special_use: Option<SpecialUse>,
    pub selectable: bool,
}

/// RFC 6154 `SPECIAL-USE` attributes relevant to the five remote Standard Folders.
///
/// Remote `\Drafts` is intentionally excluded in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpecialUse {
    Sent,
    Archive,
    Trash,
    Junk,
    All,
}

impl SpecialUse {
    /// Maps an RFC 6154 attribute name (case-insensitive, with or without leading `\`) to `SpecialUse`.
    pub fn from_imap_attr(attr: &str) -> Option<Self> {
        let norm = attr.trim().trim_start_matches('\\');
        if norm.eq_ignore_ascii_case("Sent") {
            Some(Self::Sent)
        } else if norm.eq_ignore_ascii_case("Archive") {
            Some(Self::Archive)
        } else if norm.eq_ignore_ascii_case("Trash") {
            Some(Self::Trash)
        } else if norm.eq_ignore_ascii_case("Junk") {
            Some(Self::Junk)
        } else if norm.eq_ignore_ascii_case("All") {
            Some(Self::All)
        } else {
            None
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Sent => "\\Sent",
            Self::Archive => "\\Archive",
            Self::Trash => "\\Trash",
            Self::Junk => "\\Junk",
            Self::All => "\\All",
        }
    }
}

/// Resolves the five remote Standard Folders (`Inbox`, `Sent`, `Archive`, `Trash`, `Junk`)
/// using strict precedence `ManualOverride > SpecialUse > PresetFallback` while guaranteeing
/// dual uniqueness (`standard_folder` and `remote_folder_name`) and fixed canonical `"INBOX"`.
///
/// Remote `Drafts` is never mapped or synced in v1.
pub fn resolve_folder_mappings(
    account_id: &AccountId,
    provider_kind: ProviderKind,
    discovered: &[RemoteMailbox],
    existing_manual: &HashMap<StandardFolder, String>,
) -> Vec<FolderMapping> {
    let preset = preset_for(provider_kind).folder_fallbacks;

    // Normalize discovered mailboxes (canonicalize INBOX, filter non-selectable).
    let selectable: Vec<RemoteMailbox> = discovered
        .iter()
        .filter(|m| m.selectable && !m.name.is_empty())
        .map(|m| RemoteMailbox {
            name: canonical_remote_folder_name(&m.name),
            special_use: m.special_use,
            selectable: true,
        })
        .collect();

    let mut used_remote: HashSet<String> = HashSet::new();
    let mut resolved: Vec<FolderMapping> = Vec::with_capacity(5);

    // 1. Inbox is always fixed to canonical "INBOX" and non-remappable.
    used_remote.insert(String::from("INBOX"));
    resolved.push(FolderMapping {
        account_id: account_id.clone(),
        standard_folder: StandardFolder::Inbox,
        remote_folder_name: String::from("INBOX"),
        source: FolderMappingSource::PresetFallback,
    });

    // Pass 1: Apply all valid manual overrides first so auto-resolution cannot steal their remote names.
    let mut mapped_folders: HashSet<StandardFolder> = HashSet::new();
    mapped_folders.insert(StandardFolder::Inbox);

    for folder in StandardFolder::REMAPPABLE_FOLDERS {
        if let Some(raw_name) = existing_manual.get(&folder) {
            let canonical = canonical_remote_folder_name(raw_name);
            if !canonical.is_empty()
                && canonical != "INBOX"
                && used_remote.insert(canonical.clone())
            {
                mapped_folders.insert(folder);
                resolved.push(FolderMapping {
                    account_id: account_id.clone(),
                    standard_folder: folder,
                    remote_folder_name: canonical,
                    source: FolderMappingSource::ManualOverride,
                });
            }
        }
    }

    // Pass 2: Resolve all RFC 6154 SpecialUse mappings across remaining folders before PresetFallback,
    // so an earlier folder's PresetFallback cannot steal a mailbox carrying SpecialUse for a later folder.
    for folder in StandardFolder::REMAPPABLE_FOLDERS {
        if mapped_folders.contains(&folder) {
            continue;
        }
        let special_match = match folder {
            StandardFolder::Sent => {
                find_by_special_use(&selectable, SpecialUse::Sent, &used_remote)
            }
            StandardFolder::Archive => {
                find_by_special_use(&selectable, SpecialUse::Archive, &used_remote)
                    .or_else(|| find_by_special_use(&selectable, SpecialUse::All, &used_remote))
            }
            StandardFolder::Trash => {
                find_by_special_use(&selectable, SpecialUse::Trash, &used_remote)
            }
            StandardFolder::Junk => {
                find_by_special_use(&selectable, SpecialUse::Junk, &used_remote)
            }
            StandardFolder::Inbox | StandardFolder::Drafts => None,
        };

        if let Some(remote_name) = special_match {
            used_remote.insert(remote_name.clone());
            mapped_folders.insert(folder);
            resolved.push(FolderMapping {
                account_id: account_id.clone(),
                standard_folder: folder,
                remote_folder_name: remote_name,
                source: FolderMappingSource::SpecialUse,
            });
        }
    }

    // Pass 3: PresetFallback for any still-unmapped standard folders.
    for folder in StandardFolder::REMAPPABLE_FOLDERS {
        if mapped_folders.contains(&folder) {
            continue;
        }
        let fallback_name = match folder {
            StandardFolder::Sent => preset.sent,
            StandardFolder::Archive => preset.archive,
            StandardFolder::Trash => preset.trash,
            StandardFolder::Junk => preset.junk,
            StandardFolder::Inbox | StandardFolder::Drafts => continue,
        };

        if let Some(found) = selectable
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(fallback_name) && !used_remote.contains(&m.name))
        {
            used_remote.insert(found.name.clone());
            mapped_folders.insert(folder);
            resolved.push(FolderMapping {
                account_id: account_id.clone(),
                standard_folder: folder,
                remote_folder_name: found.name.clone(),
                source: FolderMappingSource::PresetFallback,
            });
        }
    }

    resolved
}

fn find_by_special_use(
    mailboxes: &[RemoteMailbox],
    target: SpecialUse,
    used_remote: &HashSet<String>,
) -> Option<String> {
    mailboxes
        .iter()
        .find(|m| m.special_use == Some(target) && !used_remote.contains(&m.name))
        .map(|m| m.name.clone())
}
