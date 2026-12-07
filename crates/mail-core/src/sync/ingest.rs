//! 90-day windowed `mail-parser` MIME extraction with strict size, depth, and attachment caps.

use jiff::Timestamp;
use mail_parser::{HeaderValue, MessageParser, MessagePart, PartKind};
use mail_render::plain::{normalize_preview_snippet, strip_html_to_plain};
use uuid::Uuid;

use super::threading::{normalize_message_id, parse_reference_ids};
use crate::domain::{AttachmentId, MessageId, StandardFolder, canonical_remote_folder_name};

/// 90-day body caching window in milliseconds.
pub const SYNC_WINDOW_DAYS: i64 = 90;
pub const SYNC_WINDOW_MS: i64 = SYNC_WINDOW_DAYS * 24 * 60 * 60 * 1000;

/// Maximum full-message size eligible for local body/blob caching (`25 MB`).
pub const MAX_CACHED_MESSAGE_BYTES: u64 = 25 * 1024 * 1024;

/// Maximum MIME nesting depth traversed during ingestion.
pub const MAX_MIME_NESTING_DEPTH: usize = 32;

/// Maximum attachment/inline-blob records stored per message.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 200;

/// Maximum preview snippet characters.
pub const PREVIEW_SNIPPET_MAX_CHARS: usize = 200;

/// Storage state of a synced message's body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyState {
    HeadersOnly,
    Cached,
}

impl BodyState {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::HeadersOnly => "HeadersOnly",
            Self::Cached => "Cached",
        }
    }
}

/// Storage state of an attachment row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobState {
    RemoteOnly,
    Cached,
}

impl BlobState {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::RemoteOnly => "RemoteOnly",
            Self::Cached => "Cached",
        }
    }
}

/// Extracted attachment metadata (plus raw bytes for inline `cid:` blobs to persist via Copy-Commit-Sweep).
#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    pub attachment_id: AttachmentId,
    pub content_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub is_inline: bool,
    pub blob_uuid: Option<String>,
    pub blob_state: BlobState,
    pub imap_section: Option<String>,
    /// Populated only for inline `cid:` parts within the 90-day/25MB cache window.
    pub inline_bytes: Option<Vec<u8>>,
}

/// Normalized message ready for Copy-Commit-Sweep blob write and transactional SQLite upsert.
#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub message_id: MessageId,
    pub standard_folder: StandardFolder,
    pub remote_folder_name: String,
    pub uidvalidity: u32,
    pub uid: u32,
    pub rfc_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub from_name: String,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    pub cc_addresses: Vec<String>,
    pub delivered_to: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub snippet: String,
    pub received_at: String,
    pub received_at_ms: i64,
    pub size_bytes: u64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub body_state: BodyState,
    pub bodystructure_json: Option<String>,
    pub raw_html: Option<String>,
    pub raw_plain: Option<String>,
    pub attachments: Vec<ParsedAttachment>,
}

/// Input metadata from IMAP `UID FETCH` (either header-only or full RFC 822).
#[derive(Debug, Clone)]
pub struct RawImapMessage {
    pub standard_folder: StandardFolder,
    pub remote_folder_name: String,
    pub uidvalidity: u32,
    pub uid: u32,
    pub internal_date_ms: Option<i64>,
    pub size_bytes: u64,
    pub is_unread: bool,
    pub is_starred: bool,
    pub bodystructure_json: Option<String>,
    /// Full RFC 822 bytes (for `<90d` and `<=25 MB`), or header-only bytes (for `>90d` / oversized).
    pub raw_bytes: Vec<u8>,
    pub header_only: bool,
}

/// Returns `true` when a message is eligible for full body + inline blob caching.
pub fn should_cache_full_body(received_at_ms: i64, size_bytes: u64, now_ms: i64) -> bool {
    let cutoff_ms = now_ms.saturating_sub(SYNC_WINDOW_MS);
    received_at_ms >= cutoff_ms && size_bytes <= MAX_CACHED_MESSAGE_BYTES
}

/// Parses a raw IMAP message into a `ParsedMessage`, enforcing 90-day, 25 MB, 32-depth, and
/// 200-attachment caps without panicking on malformed MIME.
pub fn parse_imap_message(raw: &RawImapMessage, now_ms: i64) -> ParsedMessage {
    parse_imap_message_inner(raw, now_ms, false)
}

/// Parses an explicitly requested on-demand RFC 822 fetch (`>90`-day message), bypassing the
/// 90-day cutoff while keeping MIME depth, attachment, and 25 MB inline-blob caps intact.
pub(crate) fn parse_imap_message_for_on_demand_body(
    raw: &RawImapMessage,
    now_ms: i64,
) -> ParsedMessage {
    parse_imap_message_inner(raw, now_ms, true)
}

fn parse_imap_message_inner(
    raw: &RawImapMessage,
    now_ms: i64,
    force_cache_body: bool,
) -> ParsedMessage {
    let message_id = MessageId::new_v7();
    let canonical_folder = canonical_remote_folder_name(&raw.remote_folder_name);

    let parsed_opt = MessageParser::default().parse(&raw.raw_bytes);

    let (
        rfc_message_id,
        in_reply_to,
        references,
        from_name,
        from_address,
        to_addresses,
        cc_addresses,
        delivered_to,
        reply_to,
        subject,
        header_date_ms,
    ) = if let Some(msg) = &parsed_opt {
        let rfc_id = msg.message_id().and_then(normalize_message_id);

        let irt_raws: Vec<&str> = msg
            .in_reply_to()
            .map(|list| list.iter().collect())
            .unwrap_or_default();
        let irt_ids = parse_reference_ids(&irt_raws, rfc_id.as_deref());
        let in_reply_to = irt_ids.first().cloned();

        let ref_raws: Vec<&str> = msg
            .references()
            .map(|list| list.iter().collect())
            .unwrap_or_default();
        let references = parse_reference_ids(&ref_raws, rfc_id.as_deref());

        let (from_name, from_address) = msg
            .from()
            .and_then(|addrs| addrs.first())
            .map(|mb| {
                (
                    mb.name().unwrap_or_default().trim().to_owned(),
                    mb.address().unwrap_or_default().trim().to_owned(),
                )
            })
            .unwrap_or_default();

        let to_addresses = msg
            .to()
            .map(|addrs| {
                addrs
                    .mailboxes()
                    .filter_map(|mb| mb.address().map(|a| a.trim().to_owned()))
                    .filter(|a| !a.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let cc_addresses = msg
            .cc()
            .map(|addrs| {
                addrs
                    .mailboxes()
                    .filter_map(|mb| mb.address().map(|a| a.trim().to_owned()))
                    .filter(|a| !a.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let delivered_to = msg
            .headers()
            .iter()
            .find(|h| h.name().as_str().eq_ignore_ascii_case("Delivered-To"))
            .and_then(|h| match h.value() {
                HeaderValue::Text(s) => Some(s.trim().to_owned()),
                HeaderValue::Address(addr) => addr
                    .first()
                    .and_then(|m| m.address())
                    .map(|s| s.trim().to_owned()),
                _ => None,
            })
            .filter(|s| !s.is_empty());

        // Keep every Reply-To address: Reply uses the first, Reply All uses all.
        let reply_to = msg.reply_to().and_then(|addrs| {
            let addresses: Vec<String> = addrs
                .mailboxes()
                .filter_map(|mb| mb.address().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty())
                .collect();
            (!addresses.is_empty()).then(|| addresses.join(", "))
        });

        let subject = msg.subject().unwrap_or_default().trim().to_owned();
        let date_ms = msg
            .date()
            .and_then(|dt| dt.to_timestamp().checked_mul(1000));

        (
            rfc_id,
            in_reply_to,
            references,
            from_name,
            from_address,
            to_addresses,
            cc_addresses,
            delivered_to,
            reply_to,
            subject,
            date_ms,
        )
    } else {
        (
            None,
            None,
            Vec::new(),
            String::new(),
            String::new(),
            Vec::new(),
            Vec::new(),
            None,
            None,
            String::new(),
            None,
        )
    };

    let received_at_ms = raw.internal_date_ms.or(header_date_ms).unwrap_or(now_ms);
    let received_at = Timestamp::from_millisecond(received_at_ms)
        .unwrap_or_else(|_| Timestamp::now())
        .to_string();

    let effective_size = raw.size_bytes.max(raw.raw_bytes.len() as u64);
    let cache_body = !raw.header_only
        && (force_cache_body || should_cache_full_body(received_at_ms, effective_size, now_ms));

    let (body_state, raw_html, raw_plain, snippet, attachments) =
        if let (true, Some(msg)) = (cache_body, &parsed_opt) {
            let plain = msg.body_text(0).map(|s| s.into_owned());
            let html = msg.body_html(0).map(|s| s.into_owned());

            let snippet = if let Some(p) = plain.as_deref().filter(|s| !s.trim().is_empty()) {
                normalize_preview_snippet(p, PREVIEW_SNIPPET_MAX_CHARS)
            } else if let Some(h) = html.as_deref() {
                let stripped = strip_html_to_plain(h);
                normalize_preview_snippet(&stripped, PREVIEW_SNIPPET_MAX_CHARS)
            } else {
                String::new()
            };

            let mut attachments = extract_attachments_bounded(msg);
            if effective_size > MAX_CACHED_MESSAGE_BYTES {
                attachments.retain(|a| !a.is_inline);
            }
            (BodyState::Cached, html, plain, snippet, attachments)
        } else {
            (
                BodyState::HeadersOnly,
                None,
                None,
                String::new(),
                Vec::new(),
            )
        };

    let has_attachments = attachments.iter().any(|a| !a.is_inline);

    ParsedMessage {
        message_id,
        standard_folder: raw.standard_folder,
        remote_folder_name: canonical_folder,
        uidvalidity: raw.uidvalidity,
        uid: raw.uid,
        rfc_message_id,
        in_reply_to,
        references,
        from_name,
        from_address,
        to_addresses,
        cc_addresses,
        delivered_to,
        reply_to,
        subject,
        snippet,
        received_at,
        received_at_ms,
        size_bytes: effective_size,
        is_unread: raw.is_unread,
        is_starred: raw.is_starred,
        has_attachments,
        body_state,
        bodystructure_json: raw.bodystructure_json.clone(),
        raw_html,
        raw_plain,
        attachments,
    }
}

/// Traverses MIME parts with an explicit depth cap (`<= 32`) and attachment cap (`<= 200`),
/// tracking RFC 3501 dotted MIME section paths (`1`, `1.2`, etc.).
///
/// Inline `cid:` parts carry their decoded bytes for Copy-Commit-Sweep persistence (`BlobState::Cached`);
/// non-inline attachments store metadata only (`BlobState::RemoteOnly`).
fn extract_attachments_bounded(msg: &mail_parser::Message<'_>) -> Vec<ParsedAttachment> {
    let mut out = Vec::new();
    let root = msg.root_part();

    // Iterative DFS using `(MessagePart, depth, rfc3501_section)` to enforce `<= MAX_MIME_NESTING_DEPTH`.
    let mut stack: Vec<(MessagePart<'_>, usize, String)> = vec![(root, 0, String::new())];

    while let Some((part, depth, section)) = stack.pop() {
        if depth > MAX_MIME_NESTING_DEPTH {
            continue;
        }

        let effective_section = if section.is_empty() {
            String::from("1")
        } else {
            section
        };

        match part.kind() {
            PartKind::Multipart => {
                if depth < MAX_MIME_NESTING_DEPTH {
                    let children: Vec<MessagePart<'_>> = part.children().collect();
                    let base = if depth == 0 {
                        String::new()
                    } else {
                        effective_section
                    };
                    for (idx, child) in children.into_iter().enumerate().rev() {
                        let child_sec = if base.is_empty() {
                            format!("{}", idx + 1)
                        } else {
                            format!("{base}.{}", idx + 1)
                        };
                        stack.push((child, depth + 1, child_sec));
                    }
                }
            }
            PartKind::Message(_) => {
                if let Some(mut att) = build_attachment_record(&part, &effective_section, false) {
                    att.size_bytes = part.raw().len() as u64;
                    out.push(att);
                    if out.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
                        break;
                    }
                }
            }
            PartKind::Binary | PartKind::InlineBinary => {
                let is_inline_cid = is_inline_cid_part(&part);
                if let Some(mut att) =
                    build_attachment_record(&part, &effective_section, is_inline_cid)
                {
                    if is_inline_cid {
                        let decoded = part.decoded();
                        att.size_bytes = decoded.len() as u64;
                        att.blob_uuid = Some(Uuid::now_v7().to_string());
                        att.blob_state = BlobState::Cached;
                        att.inline_bytes = Some(decoded.into_owned());
                    } else {
                        att.size_bytes = part.decoded_len() as u64;
                    }
                    out.push(att);
                    if out.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
                        break;
                    }
                }
            }
            PartKind::Text | PartKind::Html => {
                let is_attachment = part
                    .content_disposition()
                    .is_some_and(|cd| cd.ctype().eq_ignore_ascii_case("attachment"));
                let is_inline_cid = is_inline_cid_part(&part);
                if (is_attachment || is_inline_cid)
                    && let Some(mut att) =
                        build_attachment_record(&part, &effective_section, is_inline_cid)
                {
                    if is_inline_cid {
                        let decoded = part.decoded();
                        att.size_bytes = decoded.len() as u64;
                        att.blob_uuid = Some(Uuid::now_v7().to_string());
                        att.blob_state = BlobState::Cached;
                        att.inline_bytes = Some(decoded.into_owned());
                    } else {
                        att.size_bytes = part.decoded_len() as u64;
                    }
                    out.push(att);
                    if out.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
                        break;
                    }
                }
            }
        }
    }

    out
}

fn is_inline_cid_part(part: &MessagePart<'_>) -> bool {
    let has_cid = part.content_id().is_some_and(|cid| !cid.trim().is_empty());
    if !has_cid {
        return false;
    }
    !part
        .content_disposition()
        .is_some_and(|cd| cd.ctype().eq_ignore_ascii_case("attachment"))
}

fn build_attachment_record(
    part: &MessagePart<'_>,
    imap_section: &str,
    is_inline: bool,
) -> Option<ParsedAttachment> {
    let content_id = part
        .content_id()
        .map(|cid| {
            cid.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
        .filter(|s| !s.is_empty());

    let filename = part
        .attachment_name()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();

    let mime_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_owned(),
        })
        .unwrap_or_else(|| String::from("application/octet-stream"));

    Some(ParsedAttachment {
        attachment_id: AttachmentId::new_v7(),
        content_id,
        filename,
        mime_type,
        size_bytes: 0,
        is_inline,
        blob_uuid: None,
        blob_state: BlobState::RemoteOnly,
        imap_section: Some(imap_section.to_owned()),
        inline_bytes: None,
    })
}

/// Extracts decoded attachment bytes from a raw RFC 822 message by RFC 3501 dotted section path
/// (using the same bounded MIME traversal as `extract_attachments_bounded`), with fallback to
/// matching `(expected_filename, expected_mime)` if `imap_section` is empty or unavailable.
pub fn extract_attachment_bytes_by_section(
    raw_rfc822: &[u8],
    imap_section: &str,
    expected_filename: &str,
    expected_mime: &str,
) -> Option<Vec<u8>> {
    let parser = MessageParser::default();
    let msg = parser.parse(raw_rfc822)?;
    let root = msg.root_part();
    let mut stack: Vec<(MessagePart<'_>, usize, String)> = vec![(root, 0, String::new())];
    let mut fallback: Option<Vec<u8>> = None;

    while let Some((part, depth, section)) = stack.pop() {
        if depth > MAX_MIME_NESTING_DEPTH {
            continue;
        }

        let effective_section = if section.is_empty() {
            String::from("1")
        } else {
            section
        };

        match part.kind() {
            PartKind::Multipart => {
                if depth < MAX_MIME_NESTING_DEPTH {
                    let children: Vec<MessagePart<'_>> = part.children().collect();
                    let base = if depth == 0 {
                        String::new()
                    } else {
                        effective_section
                    };
                    for (idx, child) in children.into_iter().enumerate().rev() {
                        let child_sec = if base.is_empty() {
                            format!("{}", idx + 1)
                        } else {
                            format!("{base}.{}", idx + 1)
                        };
                        stack.push((child, depth + 1, child_sec));
                    }
                }
            }
            PartKind::Message(_) => {
                if !imap_section.is_empty() && effective_section == imap_section {
                    return Some(part.raw().to_vec());
                }
                if fallback.is_none()
                    && part_matches_metadata(&part, expected_filename, expected_mime)
                {
                    fallback = Some(part.raw().to_vec());
                }
            }
            PartKind::Binary | PartKind::InlineBinary | PartKind::Text | PartKind::Html => {
                if !imap_section.is_empty() && effective_section == imap_section {
                    return Some(part.decoded().into_owned());
                }
                if fallback.is_none()
                    && !is_inline_cid_part(&part)
                    && part_matches_metadata(&part, expected_filename, expected_mime)
                {
                    fallback = Some(part.decoded().into_owned());
                }
            }
        }
    }

    fallback
}

fn part_matches_metadata(
    part: &MessagePart<'_>,
    expected_filename: &str,
    expected_mime: &str,
) -> bool {
    let filename = part.attachment_name().map(str::trim).unwrap_or_default();
    let mime_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_owned(),
        })
        .unwrap_or_else(|| String::from("application/octet-stream"));

    !expected_filename.is_empty()
        && filename.eq_ignore_ascii_case(expected_filename.trim())
        && (expected_mime.is_empty() || mime_type.eq_ignore_ascii_case(expected_mime.trim()))
}
