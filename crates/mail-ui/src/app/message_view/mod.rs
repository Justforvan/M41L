//! Focused single-canvas thread reading view state and MVU handlers.

mod attachments;
mod html_actions;
mod html_view;
mod quick_reply;
mod reply;
mod thread;
mod view;

use std::collections::{HashMap, HashSet};

use iced::widget::Id;
use mail_core::domain::{AccountId, AttachmentId, MessageId, StandardFolder, ThreadDetail, ThreadId};

pub use self::attachments::{AttachmentActionError, AttachmentActionState};
#[cfg(test)]
pub(in crate::app) use self::html_actions::REMOTE_IMAGES_UNAVAILABLE_NOTICE;
pub use self::html_view::MessageHtmlState;
#[cfg(test)]
pub(in crate::app) use self::html_view::{
    prepare_html_session_blocking, run_with_panic_containment,
};
pub use self::quick_reply::{QuickReplyFocus, QuickReplyLeave, QuickReplyOrigin, QuickReplyState};
pub(in crate::app) use self::quick_reply::{map_quick_reply_key_event, quick_reply_save_request};
pub(crate) use self::reply::has_received_source;

/// Redacted error classification for on-demand `fetch_body` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyFetchError {
    Offline,
    Other(String),
}

/// Per-message on-demand body fetch UI state for `HeadersOnly` messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageBodyFetchStatus {
    Fetching,
    Offline,
    Failed(String),
}

/// Approved non-blocking notice shown after launching Browser Fallback.
pub const BROWSER_FALLBACK_NOTICE: &str =
    "Opened in browser · Scripts removed; browser may load images.";

/// State owned by `ActiveSurface::MessageView`.
pub struct MessageViewState {
    pub account_id: Option<AccountId>,
    pub thread_id: Option<ThreadId>,
    pub folder: StandardFolder,
    pub detail: Option<ThreadDetail>,
    pub loading: bool,
    pub detail_seq: u64,
    pub auto_marked_read: bool,
    pub suppress_auto_mark_read: bool,
    pub manual_unread_requested: bool,
    pub quick_reply: QuickReplyState,
    pub body_fetch_seq: u64,
    pub body_statuses: HashMap<MessageId, MessageBodyFetchStatus>,
    pub html_seq: u64,
    pub html_states: HashMap<MessageId, MessageHtmlState>,
    /// Ephemeral session-only opt-in set for remote images (never persisted to SQLite).
    pub allow_remote_images: HashSet<MessageId>,
    pub loading_remote_images: HashSet<MessageId>,
    pub remote_image_notices: HashMap<MessageId, &'static str>,
    pub remote_images_seq: u64,
    pub plain_text_mode: bool,
    pub browser_fallback_seq: u64,
    pub browser_fallback_notice: Option<String>,
    pub attachment_seq: u64,
    pub attachment_states: HashMap<AttachmentId, AttachmentActionState>,
    pub in_flight_triage: usize,
    pub scrollable_id: Id,
}

impl MessageViewState {
    pub fn new() -> Self {
        Self {
            account_id: None,
            thread_id: None,
            folder: StandardFolder::Inbox,
            detail: None,
            loading: false,
            detail_seq: 0,
            auto_marked_read: false,
            suppress_auto_mark_read: false,
            manual_unread_requested: false,
            quick_reply: QuickReplyState::new(0),
            body_fetch_seq: 0,
            body_statuses: HashMap::new(),
            html_seq: 0,
            html_states: HashMap::new(),
            allow_remote_images: HashSet::new(),
            loading_remote_images: HashSet::new(),
            remote_image_notices: HashMap::new(),
            remote_images_seq: 0,
            plain_text_mode: false,
            browser_fallback_seq: 0,
            browser_fallback_notice: None,
            attachment_seq: 0,
            attachment_states: HashMap::new(),
            in_flight_triage: 0,
            scrollable_id: Id::unique(),
        }
    }

    pub fn clear(&mut self) {
        self.account_id = None;
        self.thread_id = None;
        self.detail = None;
        self.loading = false;
        self.detail_seq = self.detail_seq.wrapping_add(1);
        self.auto_marked_read = false;
        self.suppress_auto_mark_read = false;
        self.manual_unread_requested = false;
        self.quick_reply.clear();
        self.body_fetch_seq = self.body_fetch_seq.wrapping_add(1);
        self.body_statuses.clear();
        self.html_seq = self.html_seq.wrapping_add(1);
        self.html_states.clear();
        self.allow_remote_images.clear();
        self.loading_remote_images.clear();
        self.remote_image_notices.clear();
        self.remote_images_seq = self.remote_images_seq.wrapping_add(1);
        self.plain_text_mode = false;
        self.browser_fallback_seq = self.browser_fallback_seq.wrapping_add(1);
        self.browser_fallback_notice = None;
        self.attachment_seq = self.attachment_seq.wrapping_add(1);
        self.attachment_states.clear();
    }

    /// Returns `true` when the currently loaded thread contains at least one HTML message.
    pub fn has_html_messages(&self) -> bool {
        self.detail.as_ref().is_some_and(|detail| {
            detail
                .messages
                .iter()
                .any(|m| m.raw_html.as_deref().is_some_and(|h| !h.trim().is_empty()))
        })
    }
}
