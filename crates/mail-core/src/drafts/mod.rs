//! Pure draft seeding rules: reply recipients, identity matching, subject prefixes,
//! capped References headers, and plain forwarded body blocks.

use std::collections::HashSet;

use crate::domain::{SenderIdentity, SenderIdentityId};
use crate::store::DraftSeedSource;
use crate::sync::threading::normalize_message_id;

#[cfg(test)]
mod tests;

/// Maximum number of `References` IDs retained on a draft.
pub(crate) const MAX_REFERENCES: usize = 20;
/// Maximum `References` header byte length retained on a draft.
pub(crate) const MAX_REFERENCES_BYTES: usize = 4096;

/// Mutable fields produced by one seeding rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DraftSeed {
    pub sender_identity_id: Option<SenderIdentityId>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references_header: Option<String>,
    pub body_text: String,
}

/// Splits a raw recipient header on comma or semicolon and extracts bare addresses.
pub(crate) fn split_address_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for part in raw.split([',', ';']) {
        let Some(addr) = normalize_address_token(part) else {
            continue;
        };
        let key = addr.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(addr);
        }
    }
    out
}

fn normalize_address_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if open < close {
            trimmed[open + 1..close].trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    if candidate.is_empty()
        || candidate.chars().any(char::is_control)
        || candidate.chars().any(char::is_whitespace)
        || !candidate.contains('@')
    {
        return None;
    }
    Some(candidate.to_owned())
}

/// Adds `Re:` unless the subject already carries a reply prefix.
pub(crate) fn reply_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    if trimmed.to_ascii_lowercase().starts_with("re:") {
        trimmed.to_owned()
    } else if trimmed.is_empty() {
        String::from("Re:")
    } else {
        format!("Re: {trimmed}")
    }
}

/// Adds `Fwd:` unless the subject already carries a forward prefix.
pub(crate) fn forward_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("fwd:") || lower.starts_with("fw:") {
        trimmed.to_owned()
    } else if trimmed.is_empty() {
        String::from("Fwd:")
    } else {
        format!("Fwd: {trimmed}")
    }
}

fn normalize_reference(raw: &str) -> Option<String> {
    let without_crlf = raw.replace(['\r', '\n'], "");
    normalize_message_id(&without_crlf)
}

/// Builds a References header value: prior references plus the source ID, most recent 20 IDs,
/// deduplicated newest-first, CRLF-stripped, and capped at 4096 bytes.
pub(crate) fn build_references(prior: &[String], source_id: Option<&str>) -> Option<String> {
    let mut newest_first: Vec<String> = Vec::new();
    let mut seen = HashSet::new();

    if let Some(norm) = source_id.and_then(normalize_reference)
        && seen.insert(norm.clone())
    {
        newest_first.push(norm);
    }
    for raw in prior.iter().rev() {
        if let Some(norm) = normalize_reference(raw)
            && seen.insert(norm.clone())
        {
            newest_first.push(norm);
        }
    }

    newest_first.truncate(MAX_REFERENCES);

    let mut kept_newest_first = Vec::new();
    let mut bytes = 0usize;
    for id in newest_first {
        let extra = id.len() + usize::from(!kept_newest_first.is_empty());
        if bytes + extra > MAX_REFERENCES_BYTES {
            break;
        }
        bytes += extra;
        kept_newest_first.push(id);
    }
    kept_newest_first.reverse();
    if kept_newest_first.is_empty() {
        None
    } else {
        Some(kept_newest_first.join(" "))
    }
}

fn dedup_case_insensitive(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let key = value.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(value);
        }
    }
    out
}

fn strip_own_identities(values: Vec<String>, identities: &[SenderIdentity]) -> Vec<String> {
    let own: HashSet<String> = identities
        .iter()
        .map(|identity| identity.email_address.to_ascii_lowercase())
        .collect();
    values
        .into_iter()
        .filter(|value| !own.contains(&value.to_ascii_lowercase()))
        .collect()
}

/// Selects the sending identity by matching `To` plus `Delivered-To`, then default, then first.
pub(crate) fn match_identity(
    identities: &[SenderIdentity],
    to_addrs: &[String],
    delivered_to: Option<&str>,
) -> Option<SenderIdentityId> {
    let mut haystack: HashSet<String> =
        to_addrs.iter().map(|addr| addr.to_ascii_lowercase()).collect();
    if let Some(raw) = delivered_to {
        haystack.extend(
            split_address_list(raw)
                .into_iter()
                .map(|addr| addr.to_ascii_lowercase()),
        );
    }

    identities
        .iter()
        .find(|identity| haystack.contains(&identity.email_address.to_ascii_lowercase()))
        .or_else(|| identities.iter().find(|identity| identity.is_default))
        .or_else(|| identities.first())
        .map(|identity| identity.identity_id.clone())
}

/// Seeds a blank Compose draft with the account's default identity.
pub(crate) fn compose_seed(identities: &[SenderIdentity]) -> DraftSeed {
    DraftSeed {
        sender_identity_id: match_identity(identities, &[], None),
        ..DraftSeed::default()
    }
}

/// Seeds a Reply or Reply All draft from the selected source message.
pub(crate) fn reply_seed(
    source: &DraftSeedSource,
    identities: &[SenderIdentity],
    reply_all: bool,
) -> DraftSeed {
    let reply_targets: Vec<String> = source
        .reply_to
        .as_deref()
        .map(split_address_list)
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| {
            normalize_address_token(&source.from_address)
                .into_iter()
                .collect()
        });

    let (to_addrs, cc_addrs) = if reply_all {
        let to = dedup_case_insensitive(
            reply_targets
                .iter()
                .cloned()
                .chain(source.to_addresses.iter().cloned()),
        );
        let cc = dedup_case_insensitive(source.cc_addresses.iter().cloned());
        let to = strip_own_identities(to, identities);
        let mut cc = strip_own_identities(cc, identities);
        let to_keys: HashSet<String> =
            to.iter().map(|addr| addr.to_ascii_lowercase()).collect();
        cc.retain(|addr| !to_keys.contains(&addr.to_ascii_lowercase()));
        (to, cc)
    } else {
        (reply_targets.into_iter().take(1).collect(), Vec::new())
    };

    let sender_identity_id = match_identity(
        identities,
        &to_addrs,
        source.delivered_to.as_deref(),
    );

    DraftSeed {
        sender_identity_id,
        to_addrs,
        cc_addrs,
        bcc_addrs: Vec::new(),
        subject: reply_subject(&source.subject),
        in_reply_to: source
            .rfc_message_id
            .as_deref()
            .and_then(normalize_message_id),
        references_header: build_references(
            &source.references,
            source.rfc_message_id.as_deref(),
        ),
        body_text: String::new(),
    }
}

/// Seeds a Forward draft with the plain forwarded header block and source body.
pub(crate) fn forward_seed(
    source: &DraftSeedSource,
    identities: &[SenderIdentity],
) -> DraftSeed {
    DraftSeed {
        sender_identity_id: match_identity(identities, &[], source.delivered_to.as_deref()),
        subject: forward_subject(&source.subject),
        body_text: build_forward_body(source),
        ..DraftSeed::default()
    }
}

fn single_line(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ").trim().to_owned()
}

/// Builds the plain forwarded header block plus the source body, never emitting rich text.
pub(crate) fn build_forward_body(source: &DraftSeedSource) -> String {
    let from = if source.from_name.trim().is_empty() {
        single_line(&source.from_address)
    } else {
        format!(
            "{} <{}>",
            single_line(&source.from_name),
            single_line(&source.from_address)
        )
    };
    let mut header = String::from("Forwarded message\n");
    header.push_str(&format!("From: {from}\n"));
    if !source.received_at.trim().is_empty() {
        header.push_str(&format!("Date: {}\n", single_line(&source.received_at)));
    }
    header.push_str(&format!("Subject: {}\n", single_line(&source.subject)));
    let to_addresses: Vec<String> = source
        .to_addresses
        .iter()
        .map(|address| single_line(address))
        .collect();
    if !to_addresses.is_empty() {
        header.push_str(&format!("To: {}\n", to_addresses.join(", ")));
    }
    let cc_addresses: Vec<String> = source
        .cc_addresses
        .iter()
        .map(|address| single_line(address))
        .collect();
    if !cc_addresses.is_empty() {
        header.push_str(&format!("Cc: {}\n", cc_addresses.join(", ")));
    }
    header.push('\n');
    header.push_str(source.body_plain.trim_end());
    header.push('\n');
    header
}
