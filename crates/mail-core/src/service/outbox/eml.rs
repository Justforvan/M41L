use lettre::address::Address;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};

use super::{MAX_OUTBOUND_ATTACHMENT_BYTES, MAX_OUTBOUND_ATTACHMENTS};
use crate::domain::DraftAttachment;
use crate::error::CoreError;
use crate::sync::threading::parse_reference_ids;

pub(in crate::service) fn check_outbound_attachment_caps(
    count: usize,
    size_bytes: u64,
) -> Result<(), CoreError> {
    if count > MAX_OUTBOUND_ATTACHMENTS {
        return Err(CoreError::Validation("Too many attachments"));
    }
    if size_bytes > MAX_OUTBOUND_ATTACHMENT_BYTES {
        return Err(CoreError::Validation("Attachment too large"));
    }
    Ok(())
}

/// Builds the canonical `text/plain` EML with typed headers and attachment parts. Bcc is applied
/// to the builder but lettre drops the Bcc header from `formatted()` output.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_canonical_eml(
    from_display_name: &str,
    from_email: &str,
    to_addrs: &[String],
    cc_addrs: &[String],
    bcc_addrs: &[String],
    subject: &str,
    body_text: &str,
    rfc_message_id: &str,
    in_reply_to: Option<&str>,
    references_header: Option<&str>,
    attachments: &[(DraftAttachment, Vec<u8>)],
) -> Result<Vec<u8>, CoreError> {
    let from_email = from_email
        .parse::<Address>()
        .map_err(|_| CoreError::Validation("Invalid From email address"))?;
    let display_name = from_display_name
        .replace(['\r', '\n'], " ")
        .trim()
        .to_owned();
    let from = Mailbox::new(
        (!display_name.is_empty()).then_some(display_name),
        from_email,
    );

    let mut builder = Message::builder()
        .message_id(Some(format!("<{rfc_message_id}>")))
        .from(from)
        .date_now()
        .subject(subject.replace(['\r', '\n'], " "));

    for raw in to_addrs {
        builder = builder.to(parse_mailbox(raw)?);
    }
    for raw in cc_addrs {
        builder = builder.cc(parse_mailbox(raw)?);
    }
    for raw in bcc_addrs {
        builder = builder.bcc(parse_mailbox(raw)?);
    }

    if let Some(raw) = in_reply_to {
        let ids = parse_reference_ids(&[raw], None);
        if let Some(id) = ids.first() {
            builder = builder.in_reply_to(format!("<{id}>"));
        }
    }
    if let Some(raw) = references_header {
        let ids = parse_reference_ids(&[raw], None);
        if !ids.is_empty() {
            let header = ids
                .iter()
                .map(|id| format!("<{id}>"))
                .collect::<Vec<_>>()
                .join(" ");
            builder = builder.references(header);
        }
    }

    let message = if attachments.is_empty() {
        builder
            .singlepart(SinglePart::plain(body_text.to_owned()))
            .map_err(|_| CoreError::Runtime {
                op: "build_canonical_eml",
                reason: "message_build_failed",
            })?
    } else {
        let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(body_text.to_owned()));
        for (attachment, bytes) in attachments {
            let content_type = ContentType::parse(&attachment.mime_type)
                .or_else(|_| ContentType::parse("application/octet-stream"))
                .map_err(|_| CoreError::Runtime {
                    op: "build_canonical_eml",
                    reason: "attachment_content_type_unavailable",
                })?;
            multipart = multipart.singlepart(
                Attachment::new(attachment.filename.clone()).body(bytes.clone(), content_type),
            );
        }
        builder
            .multipart(multipart)
            .map_err(|_| CoreError::Runtime {
                op: "build_canonical_eml",
                reason: "message_build_failed",
            })?
    };

    Ok(message.formatted())
}

fn parse_mailbox(raw: &str) -> Result<Mailbox, CoreError> {
    let address = raw
        .trim()
        .parse::<Address>()
        .map_err(|_| CoreError::Validation("Invalid To"))?;
    Ok(Mailbox::new(None, address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::AttachmentId;

    #[test]
    fn outbound_attachment_caps_allow_the_limit_and_reject_either_excess() {
        assert_eq!(
            check_outbound_attachment_caps(
                MAX_OUTBOUND_ATTACHMENTS,
                MAX_OUTBOUND_ATTACHMENT_BYTES
            ),
            Ok(())
        );
        assert_eq!(
            check_outbound_attachment_caps(1, MAX_OUTBOUND_ATTACHMENT_BYTES + 1),
            Err(CoreError::Validation("Attachment too large"))
        );
        assert_eq!(
            check_outbound_attachment_caps(MAX_OUTBOUND_ATTACHMENTS + 1, 0),
            Err(CoreError::Validation("Too many attachments"))
        );
    }

    #[test]
    fn canonical_eml_keeps_threading_headers_attachments_and_omits_bcc() {
        let attachment = DraftAttachment {
            attachment_id: AttachmentId::new_v7(),
            filename: String::from("report.txt"),
            mime_type: String::from("text/plain"),
            size_bytes: 5,
            blob_path: String::new(),
            blob_available: true,
        };
        let eml = build_canonical_eml(
            "Me",
            "me@example.test",
            &[String::from("to@example.test")],
            &[String::from("cc@example.test")],
            &[String::from("hidden@example.test")],
            "Outbox subject",
            "Hello",
            "abc@example.test",
            Some("<parent@example.test>"),
            Some("root@example.test parent@example.test"),
            &[(attachment, b"bytes".to_vec())],
        )
        .expect("build eml");

        let text = String::from_utf8_lossy(&eml);
        let lower = text.to_ascii_lowercase();
        assert!(text.contains("Message-ID: <abc@example.test>"));
        assert!(text.contains("In-Reply-To: <parent@example.test>"));
        assert!(
            text.contains("References: <root@example.test> <parent@example.test>"),
            "{text}"
        );
        assert!(!lower.contains("\r\nbcc:"));
        assert!(!lower.contains("\nbcc:"));
        assert!(text.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(text.contains("filename=\"report.txt\""));
    }
}
