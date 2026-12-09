//! Header-only JWZ-lite per-account threading with cycle detection and deterministic UUIDv7 merges.

use std::collections::HashSet;

use crate::domain::ThreadId;

/// Normalizes an RFC 5322 `Message-ID` token by trimming ASCII whitespace and stripping `<...>`.
///
/// Returns `None` for empty or control-character-only tokens.
pub fn normalize_message_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() || stripped.chars().any(char::is_control) {
        return None;
    }
    Some(stripped.to_owned())
}

/// Parses an `In-Reply-To` or `References` header value into ordered, deduplicated normalized IDs,
/// excluding `self_id` (cycle break) and capping to a safe bound.
pub fn parse_reference_ids(raw_values: &[&str], self_id: Option<&str>) -> Vec<String> {
    const MAX_REFERENCES: usize = 128;
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(sid) = self_id.and_then(normalize_message_id) {
        seen.insert(sid.to_ascii_lowercase());
    }

    let mut out = Vec::new();
    for raw in raw_values {
        // Extract `<...>` tokens first; fall back to whitespace-separated tokens if unbracketed.
        let mut cursor = *raw;
        let mut found_bracketed = false;
        while let Some(open) = cursor.find('<') {
            let after_open = &cursor[open + 1..];
            let Some(close) = after_open.find('>') else {
                break;
            };
            found_bracketed = true;
            let token = &after_open[..close];
            if let Some(norm) = normalize_message_id(token)
                && seen.insert(norm.to_ascii_lowercase())
            {
                out.push(norm);
                if out.len() >= MAX_REFERENCES {
                    return out;
                }
            }
            cursor = &after_open[close + 1..];
        }

        if !found_bracketed {
            for part in raw.split_ascii_whitespace() {
                if let Some(norm) = normalize_message_id(part)
                    && seen.insert(norm.to_ascii_lowercase())
                {
                    out.push(norm);
                    if out.len() >= MAX_REFERENCES {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Outcome of resolving which `ThreadId` an incoming message belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadResolution {
    pub surviving_thread_id: ThreadId,
    /// Distinct non-surviving thread IDs that must be merged into `surviving_thread_id`.
    pub merged_thread_ids: Vec<ThreadId>,
    pub created_new_thread: bool,
}

/// Deterministically selects the surviving `ThreadId` from candidate existing threads.
///
/// - If `candidates` is empty, creates a fresh UUIDv7 `ThreadId`.
/// - Otherwise picks `min()` (earliest UUIDv7 lexicographically) and returns all other distinct
///   candidates sorted in `merged_thread_ids`.
pub fn resolve_thread_candidates(candidates: &[ThreadId]) -> ThreadResolution {
    if candidates.is_empty() {
        return ThreadResolution {
            surviving_thread_id: ThreadId::new_v7(),
            merged_thread_ids: Vec::new(),
            created_new_thread: true,
        };
    }

    let mut unique: Vec<ThreadId> = Vec::with_capacity(candidates.len());
    let mut seen: HashSet<&ThreadId> = HashSet::new();
    for id in candidates {
        if seen.insert(id) {
            unique.push(id.clone());
        }
    }
    unique.sort();

    let surviving = unique.remove(0);
    ThreadResolution {
        surviving_thread_id: surviving,
        merged_thread_ids: unique,
        created_new_thread: false,
    }
}
