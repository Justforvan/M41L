//! Full-width plain-text Composer state, debounced auto-save, draft reopening, and attachment rows.

mod attachments;
mod editing;
mod focus;
mod lifecycle;
mod view;

pub(in crate::app) use self::focus::map_composer_key_event;

use std::time::Duration;

use iced::widget::{Id, text_editor};
use mail_core::domain::{
    AccountId, DraftAttachment, DraftId, SaveDraftRequest, SenderIdentityId, ThreadId,
};

use crate::app::ActiveSurface;

/// Quiet save indicator states owned by the Composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerSaveStatus {
    Idle,
    Dirty,
    Saving,
    Saved,
}

/// Whether this editor created a fresh draft or reopened an existing row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerOrigin {
    New,
    Reopened,
}

/// The three mutable recipient/subject fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerField {
    To,
    Cc,
    Bcc,
    Subject,
}

/// Visual-order keyboard focus targets in the Composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerFocus {
    Back,
    From,
    To,
    CcToggle,
    Cc,
    BccToggle,
    Bcc,
    Subject,
    Body,
    AttachmentRemove(usize),
    Attach,
    Discard,
    Send,
}

/// State owned by `ActiveSurface::Composer`.
pub struct ComposerState {
    pub draft_id: DraftId,
    pub account_id: AccountId,
    pub thread_id: Option<ThreadId>,
    pub return_to: ActiveSurface,
    pub origin: ComposerOrigin,
    pub preparing: bool,
    pub from_identity: Option<SenderIdentityId>,
    pub to_text: String,
    pub cc_text: String,
    pub bcc_text: String,
    pub subject: String,
    pub body: text_editor::Content,
    pub last_body_text: String,
    pub focus: Option<ComposerFocus>,
    pub to_input_id: Id,
    pub cc_input_id: Id,
    pub bcc_input_id: Id,
    pub subject_input_id: Id,
    pub body_id: Id,
    pub blur_id: Id,
    pub show_cc: bool,
    pub show_bcc: bool,
    pub attachments: Vec<DraftAttachment>,
    pub attachment_seq: u64,
    pub attachment_ops: usize,
    pub to_touched: bool,
    pub cc_touched: bool,
    pub bcc_touched: bool,
    pub subject_touched: bool,
    pub body_touched: bool,
    pub identity_touched: bool,
    pub user_edited: bool,
    pub dirty: bool,
    pub save_seq: u64,
    pub save_status: ComposerSaveStatus,
    pub pending_exit: bool,
    pub discarding: bool,
    pub sending: bool,
}

impl ComposerState {
    fn new(
        draft_id: DraftId,
        account_id: AccountId,
        return_to: ActiveSurface,
        origin: ComposerOrigin,
    ) -> Self {
        Self {
            draft_id,
            account_id,
            thread_id: None,
            return_to,
            origin,
            preparing: true,
            from_identity: None,
            to_text: String::new(),
            cc_text: String::new(),
            bcc_text: String::new(),
            subject: String::new(),
            body: text_editor::Content::new(),
            last_body_text: String::new(),
            focus: None,
            to_input_id: Id::unique(),
            cc_input_id: Id::unique(),
            bcc_input_id: Id::unique(),
            subject_input_id: Id::unique(),
            body_id: Id::unique(),
            blur_id: Id::unique(),
            show_cc: false,
            show_bcc: false,
            attachments: Vec::new(),
            attachment_seq: 0,
            attachment_ops: 0,
            to_touched: false,
            cc_touched: false,
            bcc_touched: false,
            subject_touched: false,
            body_touched: false,
            identity_touched: false,
            user_edited: false,
            dirty: false,
            save_seq: 0,
            save_status: ComposerSaveStatus::Idle,
            pending_exit: false,
            discarding: false,
            sending: false,
        }
    }
}

pub(in crate::app) fn composer_save_request(composer: &ComposerState) -> Option<SaveDraftRequest> {
    Some(SaveDraftRequest {
        draft_id: composer.draft_id.clone(),
        account_id: composer.account_id.clone(),
        sender_identity_id: composer.from_identity.clone(),
        to_addrs: split_recipients(&composer.to_text),
        cc_addrs: split_recipients(&composer.cc_text),
        bcc_addrs: split_recipients(&composer.bcc_text),
        subject: composer.subject.clone(),
        body_text: composer.body.text(),
    })
}

/// Splits raw recipient text on comma or semicolon outside double quotes, preserving user text
/// for storage.
pub(crate) fn split_recipients(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_recipient_parts(raw) {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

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

/// Shared debounce interval for every Composer edit.
pub(crate) const COMPOSER_DEBOUNCE: Duration = Duration::from_millis(400);

#[cfg(test)]
mod tests {
    use super::split_recipients;

    #[test]
    fn split_recipients_keeps_raw_text_and_drops_blanks() {
        assert_eq!(
            split_recipients("a@example.com, b@example.com; c@example.com ; ;"),
            vec!["a@example.com", "b@example.com", "c@example.com"]
        );
        assert!(split_recipients("   ").is_empty());
    }

    #[test]
    fn split_recipients_keeps_quoted_commas_and_semicolons() {
        assert_eq!(
            split_recipients(
                "\"Doe, John\" <john@example.com>, \"Doe; Jane\" <jane@example.com>; plain@example.com"
            ),
            vec![
                "\"Doe, John\" <john@example.com>",
                "\"Doe; Jane\" <jane@example.com>",
                "plain@example.com"
            ]
        );
        assert_eq!(
            split_recipients("\"Escaped \\\" quote, still one\" <q@example.com>"),
            vec!["\"Escaped \\\" quote, still one\" <q@example.com>"]
        );
    }
}
