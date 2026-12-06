//! Focused single-canvas thread reading view state and MVU handlers.

mod attachments;
mod html_actions;
mod html_view;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use iced::Task;
use iced::widget::{Id, operation, scrollable, text_editor};
use mail_core::domain::{
    AccountId, AttachmentId, DraftId, DraftKind, DraftPrefill, FetchedBodyDetail, LocalDraft,
    MessageBodyState, MessageId, SaveDraftRequest, StandardFolder, ThreadDetail, ThreadId,
    ThreadMessageDetail, ThreadTriageAction, TriageOutcome,
};
use mail_core::error::CoreError;

pub use self::attachments::{AttachmentActionError, AttachmentActionState};
#[cfg(test)]
pub(in crate::app) use self::html_actions::REMOTE_IMAGES_UNAVAILABLE_NOTICE;
pub use self::html_view::MessageHtmlState;
#[cfg(test)]
pub(in crate::app) use self::html_view::{
    prepare_html_session_blocking, run_with_panic_containment,
};
use crate::app::composer::{COMPOSER_DEBOUNCE, ComposerSaveStatus};
use crate::app::{ActiveSurface, AppState, Message, format_user_error};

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

/// Visual-order keyboard focus targets in the Quick Reply dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickReplyFocus {
    Body,
    Expand,
    Send,
}

/// Whether the dock created a fresh row or reopened an existing QuickReply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickReplyOrigin {
    New,
    Reopened,
}

/// Deferred navigation to run after the dock saves or discards its current edit.
#[derive(Debug, Clone)]
pub enum QuickReplyLeave {
    Back,
    ThreadSwitch {
        account_id: AccountId,
        thread_id: ThreadId,
    },
    Triage(ThreadTriageAction),
    MergeReload,
}

/// State owned by the inline Quick Reply dock below the final thread message.
pub struct QuickReplyState {
    pub seq: u64,
    pub draft: Option<LocalDraft>,
    pub body: text_editor::Content,
    pub last_body_text: String,
    pub focus: Option<QuickReplyFocus>,
    pub body_id: Id,
    pub blur_id: Id,
    pub preparing: bool,
    pub origin: QuickReplyOrigin,
    /// Minted id for a fresh auto-created QuickReply; absent when reopening from Drafts.
    pub pending_draft_id: Option<DraftId>,
    /// Clicked Drafts row id; its body is loaded instead of find-or-create.
    pub opening_draft_id: Option<DraftId>,
    pub user_edited: bool,
    pub dirty: bool,
    pub save_seq: u64,
    pub save_status: ComposerSaveStatus,
    pub pending_leave: Option<QuickReplyLeave>,
    pub expand_pending: bool,
    pub promoting: bool,
    pub sending: bool,
}

impl QuickReplyState {
    fn new(seq: u64) -> Self {
        Self {
            seq,
            draft: None,
            body: text_editor::Content::new(),
            last_body_text: String::new(),
            focus: None,
            body_id: Id::unique(),
            blur_id: Id::unique(),
            preparing: false,
            origin: QuickReplyOrigin::New,
            pending_draft_id: None,
            opening_draft_id: None,
            user_edited: false,
            dirty: false,
            save_seq: 0,
            save_status: ComposerSaveStatus::Idle,
            pending_leave: None,
            expand_pending: false,
            promoting: false,
            sending: false,
        }
    }

    fn clear(&mut self) {
        let seq = self.seq.wrapping_add(1);
        *self = Self::new(seq);
    }

    pub(in crate::app) fn draft_id(&self) -> Option<&DraftId> {
        self.draft.as_ref().map(|draft| &draft.draft_id)
    }
}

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

/// Matches `load_triage_candidates` in `mail-core` for `SetRead`/`SetStarred`: disposal views
/// scope strictly to `active_folder`, while non-disposal views span all non-disposal folders.
fn is_in_flag_triage_scope(msg_folder: StandardFolder, active_folder: StandardFolder) -> bool {
    if active_folder.is_disposal() {
        msg_folder == active_folder
    } else {
        !matches!(
            msg_folder,
            StandardFolder::Trash | StandardFolder::Junk | StandardFolder::Drafts
        )
    }
}

/// Latest received message in the thread, falling back to the newest message.
fn latest_reply_source(detail: &ThreadDetail) -> Option<&ThreadMessageDetail> {
    detail
        .messages
        .iter()
        .rev()
        .find(|msg| msg.standard_folder != StandardFolder::Sent)
        .or_else(|| detail.messages.last())
}

/// Whether a thread has at least one visible received message to reply to.
pub(crate) fn has_received_source(detail: &ThreadDetail) -> bool {
    detail.messages.iter().any(|msg| {
        !matches!(
            msg.standard_folder,
            StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
        )
    })
}

impl AppState {
    /// Opens a thread into `ActiveSurface::MessageView`, optimistically marking unread messages
    /// in the active folder read without mutating `MailboxList`'s scroll offset or filters.
    pub(in crate::app) fn handle_open_thread(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        if self.surface == ActiveSurface::MessageView
            && self.message_view.thread_id.as_ref() != Some(&thread_id)
            && let Some(task) = self.flush_quick_reply_before(
                QuickReplyLeave::ThreadSwitch {
                    account_id: account_id.clone(),
                    thread_id: thread_id.clone(),
                },
                true,
            )
        {
            return task;
        }
        let folder = self.mailbox.folder;
        self.mailbox.floating_menu = None;
        self.error_banner = None;
        self.surface = ActiveSurface::MessageView;

        self.message_view.clear();
        self.message_view.account_id = Some(account_id.clone());
        self.message_view.thread_id = Some(thread_id.clone());
        self.message_view.folder = folder;
        self.message_view.loading = true;

        let mut tasks = Vec::with_capacity(2);
        let row_is_unread = self
            .mailbox
            .page
            .rows
            .iter()
            .find(|r| r.thread_id == thread_id)
            .is_some_and(|r| r.is_unread);

        if row_is_unread && folder != StandardFolder::Drafts {
            self.message_view.auto_marked_read = true;
            self.apply_optimistic_mailbox_read(&thread_id, true);
            tasks.push(self.spawn_message_view_triage_task(
                account_id,
                thread_id,
                folder,
                ThreadTriageAction::SetRead(true),
            ));
        }

        tasks.push(self.reload_thread_detail_task());
        Task::batch(tasks)
    }

    /// Opens Message View for a QuickReply Drafts row without marking the thread read.
    pub(in crate::app) fn open_message_view_for_quick_reply(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        folder: StandardFolder,
        draft_id: DraftId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.mailbox.floating_menu = None;
        self.error_banner = None;
        self.surface = ActiveSurface::MessageView;
        self.message_view.clear();
        self.message_view.account_id = Some(account_id);
        self.message_view.thread_id = Some(thread_id);
        self.message_view.folder = folder;
        self.message_view.loading = true;
        self.message_view.suppress_auto_mark_read = true;
        self.message_view.quick_reply.opening_draft_id = Some(draft_id);
        self.message_view.quick_reply.preparing = true;
        self.reload_thread_detail_task()
    }

    /// Opens a QuickReply Drafts row, promoting it to Composer when its thread is already gone.
    pub(in crate::app) fn handle_open_quick_reply_draft(
        &mut self,
        account_id: AccountId,
        thread_id: Option<ThreadId>,
        thread_folder: Option<StandardFolder>,
        draft_id: DraftId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        match thread_id {
            Some(thread_id) => self.open_message_view_for_quick_reply(
                account_id,
                thread_id,
                thread_folder.unwrap_or(StandardFolder::Inbox),
                draft_id,
            ),
            None => self.spawn_orphan_quick_reply_promote(account_id, draft_id),
        }
    }

    /// Returns from `MessageView` to `MailboxList`, preserving folder, scope, filters/search,
    /// and restoring the exact prior `scroll_offset_y`.
    pub(in crate::app) fn handle_back_from_message_view(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        if let Some(task) = self.flush_quick_reply_before(QuickReplyLeave::Back, true) {
            return task;
        }
        self.exit_message_view_to_mailbox()
    }

    pub(in crate::app) fn exit_message_view_to_mailbox(&mut self) -> Task<Message> {
        let restore_scroll = self.exit_message_view_without_reload();
        Task::batch([restore_scroll, self.reload_mailbox_data_task()])
    }

    fn exit_message_view_without_reload(&mut self) -> Task<Message> {
        let discard_id = {
            let quick = &self.message_view.quick_reply;
            (quick.origin == QuickReplyOrigin::New && !quick.user_edited)
                .then(|| {
                    quick
                        .draft_id()
                        .or(quick.pending_draft_id.as_ref())
                        .cloned()
                })
                .flatten()
        };
        self.surface = ActiveSurface::MailboxList;
        self.message_view.clear();
        self.error_banner = None;
        let restore_scroll = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            scrollable::AbsoluteOffset {
                x: 0.0,
                y: self.mailbox.scroll_offset_y,
            },
        );
        match discard_id {
            Some(draft_id) => Task::batch([
                restore_scroll,
                self.spawn_quick_reply_exit_discard(draft_id),
            ]),
            None => restore_scroll,
        }
    }

    fn spawn_quick_reply_exit_discard(&self, draft_id: DraftId) -> Task<Message> {
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                if let Err(err) = core.discard_draft(&draft_id).await {
                    tracing::warn!(
                        target: "mail_ui::message_view",
                        "quick_reply_exit_discard_failed={err}"
                    );
                }
            },
            |_| Message::QuickReplyStaleDiscardFinished,
        )
    }

    pub(in crate::app) fn reload_thread_detail_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.surface != ActiveSurface::MessageView {
            return Task::none();
        }
        let Some(thread_id) = self.message_view.thread_id.clone() else {
            return Task::none();
        };
        self.message_view.detail_seq = self.message_view.detail_seq.wrapping_add(1);
        let seq = self.message_view.detail_seq;
        let folder = self.message_view.folder;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.load_thread_detail(&thread_id, folder)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::ThreadDetailLoaded(seq, res),
        )
    }

    pub(in crate::app) fn handle_thread_detail_loaded(
        &mut self,
        seq: u64,
        result: Result<Option<ThreadDetail>, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq < self.message_view.detail_seq
        {
            return Task::none();
        }
        self.message_view.loading = false;

        match result {
            Ok(Some(mut detail)) => {
                if detail.messages.is_empty()
                    && let (Some(account_id), Some(draft_id)) = (
                        self.message_view.account_id.clone(),
                        self.message_view.quick_reply.opening_draft_id.clone(),
                    )
                {
                    self.message_view.quick_reply.preparing = false;
                    self.message_view.quick_reply.opening_draft_id = None;
                    return self.spawn_orphan_quick_reply_promote(account_id, draft_id);
                }
                let mut tasks = Vec::new();
                let folder = self.message_view.folder;

                // If opening from a state not already marked read in MailboxList, mark unread
                // messages in the active folder read once per thread open. QuickReply Drafts
                // entries suppress this so recovery never changes read state.
                if !self.message_view.auto_marked_read
                    && !self.message_view.suppress_auto_mark_read
                {
                    self.message_view.auto_marked_read = true;
                    let has_folder_unread = folder != StandardFolder::Drafts
                        && detail
                            .messages
                            .iter()
                            .any(|m| m.is_unread && is_in_flag_triage_scope(m.standard_folder, folder));
                    if has_folder_unread {
                        for msg in &mut detail.messages {
                            if is_in_flag_triage_scope(msg.standard_folder, folder) {
                                msg.is_unread = false;
                            }
                        }
                        detail.is_unread = detail.messages.iter().any(|m| m.is_unread);
                        self.apply_optimistic_mailbox_read(&detail.thread_id, true);
                        tasks.push(self.spawn_message_view_triage_task(
                            detail.account_id.clone(),
                            detail.thread_id.clone(),
                            folder,
                            ThreadTriageAction::SetRead(true),
                        ));
                    }
                } else if self.message_view.in_flight_triage > 0
                    && !self.message_view.manual_unread_requested
                    && !self.message_view.suppress_auto_mark_read
                    && folder != StandardFolder::Drafts
                {
                    // `load_thread_detail` completed before the open-time `SetRead(true)` commit:
                    // keep scoped messages optimistically read until the write lands.
                    for msg in &mut detail.messages {
                        if is_in_flag_triage_scope(msg.standard_folder, folder) {
                            msg.is_unread = false;
                        }
                    }
                    detail.is_unread = detail.messages.iter().any(|m| m.is_unread);
                }

                // Clear status entries for messages that are now cached, auto-fetch any newly
                // observed `HeadersOnly` messages, and prepare sanitized HTML sessions on
                // `spawn_blocking` for cached HTML messages.
                for msg in &detail.messages {
                    if msg.body_state == MessageBodyState::Cached {
                        self.message_view.body_statuses.remove(&msg.message_id);
                        if let Some(raw_html) =
                            msg.raw_html.as_deref().filter(|h| !h.trim().is_empty())
                            && !self.message_view.html_states.contains_key(&msg.message_id)
                        {
                            tasks.push(self.spawn_prepare_html_task(
                                msg.account_id.clone(),
                                msg.message_id.clone(),
                                raw_html.to_owned(),
                                msg.raw_plain.clone(),
                            ));
                        }
                    } else if !self.message_view.body_statuses.contains_key(&msg.message_id) {
                        tasks.push(self.spawn_fetch_body_task(
                            msg.account_id.clone(),
                            msg.message_id.clone(),
                        ));
                    }
                }

                self.message_view.detail = Some(detail);
                let quick_reply_task = self.start_quick_reply_for_thread();
                tasks.push(quick_reply_task);
                Task::batch(tasks)
            }
            Ok(None) => {
                if let (Some(account_id), Some(draft_id)) = (
                    self.message_view.account_id.clone(),
                    self.message_view.quick_reply.opening_draft_id.clone(),
                ) {
                    return self.spawn_orphan_quick_reply_promote(account_id, draft_id);
                }
                self.exit_message_view_to_mailbox()
            }
            Err(err) => {
                tracing::error!(target: "mail_ui::message_view", "thread_detail_load_failed={err}");
                let state = &mut self.message_view.quick_reply;
                state.preparing = false;
                state.opening_draft_id = None;
                state.pending_draft_id = None;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(in crate::app) fn handle_fetch_message_body(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
    ) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || matches!(
                self.message_view.body_statuses.get(&message_id),
                Some(MessageBodyFetchStatus::Fetching)
            )
        {
            return Task::none();
        }
        self.spawn_fetch_body_task(account_id, message_id)
    }

    fn spawn_fetch_body_task(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
    ) -> Task<Message> {
        self.message_view
            .body_statuses
            .insert(message_id.clone(), MessageBodyFetchStatus::Fetching);
        let seq = self.message_view.body_fetch_seq;
        let msg_for_cb = message_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.fetch_body(&account_id, &message_id)
                    .await
                    .map_err(|err| match err {
                        CoreError::BodyUnavailableOffline => BodyFetchError::Offline,
                        other => BodyFetchError::Other(format_user_error(&other)),
                    })
            },
            move |res| Message::BodyFetched(seq, msg_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_message_body_fetched(
        &mut self,
        seq: u64,
        message_id: MessageId,
        result: Result<FetchedBodyDetail, BodyFetchError>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.body_fetch_seq
        {
            return Task::none();
        }

        match result {
            Ok(fetched) => {
                self.message_view.body_statuses.remove(&message_id);
                let mut html_prep_args: Option<(AccountId, String, Option<String>)> = None;
                if let Some(detail) = self.message_view.detail.as_mut()
                    && let Some(msg) = detail
                        .messages
                        .iter_mut()
                        .find(|m| m.message_id == message_id)
                {
                    msg.body_state = fetched.body_state;
                    msg.body_plain = fetched.body_plain;
                    msg.raw_plain = fetched.raw_plain;
                    msg.raw_html = fetched.raw_html;
                    msg.snippet = fetched.snippet;
                    msg.has_attachments = fetched.has_attachments;
                    msg.attachments = fetched.attachments;
                    if let Some(raw_html) =
                        msg.raw_html.as_deref().filter(|h| !h.trim().is_empty())
                    {
                        html_prep_args = Some((
                            msg.account_id.clone(),
                            raw_html.to_owned(),
                            msg.raw_plain.clone(),
                        ));
                    }
                }
                if let Some((account_id, raw_html, raw_plain)) = html_prep_args
                    && !self.message_view.html_states.contains_key(&message_id)
                {
                    return self.spawn_prepare_html_task(
                        account_id,
                        message_id,
                        raw_html,
                        raw_plain,
                    );
                }
            }
            Err(BodyFetchError::Offline) => {
                self.message_view
                    .body_statuses
                    .insert(message_id, MessageBodyFetchStatus::Offline);
            }
            Err(BodyFetchError::Other(err)) => {
                self.message_view
                    .body_statuses
                    .insert(message_id, MessageBodyFetchStatus::Failed(err));
            }
        }
        Task::none()
    }

    pub(in crate::app) fn handle_reply_from_message_view(
        &mut self,
        reply_all: bool,
    ) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView
            || self.shutting_down
            || self.modal.is_some()
        {
            return Task::none();
        }
        let (Some(account_id), Some(thread_id)) = (
            self.message_view.account_id.clone(),
            self.message_view.thread_id.clone(),
        ) else {
            return Task::none();
        };
        let Some(source) = self
            .message_view
            .detail
            .as_ref()
            .and_then(latest_reply_source)
            .map(|msg| msg.message_id.clone())
        else {
            self.error_banner = Some(String::from("No message to reply to"));
            return Task::none();
        };
        let prefill = if reply_all {
            DraftPrefill::ReplyAll {
                thread_id,
                source_message_id: Some(source),
            }
        } else {
            DraftPrefill::Reply {
                thread_id,
                source_message_id: Some(source),
            }
        };
        self.open_composer(Some(account_id), prefill)
    }

    pub(in crate::app) fn handle_forward_from_message_view(&mut self) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView
            || self.shutting_down
            || self.modal.is_some()
        {
            return Task::none();
        }
        let (Some(account_id), Some(thread_id)) = (
            self.message_view.account_id.clone(),
            self.message_view.thread_id.clone(),
        ) else {
            return Task::none();
        };
        let Some(source) = self
            .message_view
            .detail
            .as_ref()
            .and_then(|detail| detail.messages.last())
            .map(|msg| msg.message_id.clone())
        else {
            self.error_banner = Some(String::from("No message to forward"));
            return Task::none();
        };
        self.open_composer(
            Some(account_id),
            DraftPrefill::Forward {
                thread_id,
                source_message_id: Some(source),
            },
        )
    }

    pub(in crate::app) fn handle_message_view_triage_requested(
        &mut self,
        action: ThreadTriageAction,
    ) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView
            || self.shutting_down
            || self.modal.is_some()
        {
            return Task::none();
        }
        let (Some(account_id), Some(thread_id)) = (
            self.message_view.account_id.clone(),
            self.message_view.thread_id.clone(),
        ) else {
            return Task::none();
        };
        let active_folder = self.message_view.folder;
        if active_folder == StandardFolder::Drafts
            || (action == ThreadTriageAction::ArchiveThreadInboxOnly
                && active_folder != StandardFolder::Inbox)
            || (action == ThreadTriageAction::MarkNotJunk && active_folder != StandardFolder::Junk)
        {
            return Task::none();
        }
        let opens_modal = action == ThreadTriageAction::ExpungeFromTrash
            || (action == ThreadTriageAction::MoveToTrash && active_folder == StandardFolder::Trash);
        let exits_immediately = matches!(
            action,
            ThreadTriageAction::ArchiveThreadInboxOnly
                | ThreadTriageAction::MoveToTrash
                | ThreadTriageAction::MarkNotJunk
        ) && !opens_modal;
        if opens_modal || exits_immediately {
            if let Some(task) = self.flush_quick_reply_before(
                QuickReplyLeave::Triage(action),
                exits_immediately,
            ) {
                return task;
            }
        }
        if action == ThreadTriageAction::ExpungeFromTrash
            || (action == ThreadTriageAction::MoveToTrash && active_folder == StandardFolder::Trash)
        {
            let subject = self
                .message_view
                .detail
                .as_ref()
                .map(|d| d.subject.clone())
                .unwrap_or_default();
            return self.handle_request_expunge_from_trash(account_id, thread_id, subject);
        }

        match action {
            ThreadTriageAction::SetRead(read) => {
                self.message_view.auto_marked_read = true;
                self.message_view.manual_unread_requested = !read;
                if let Some(detail) = self.message_view.detail.as_mut() {
                    for msg in &mut detail.messages {
                        if is_in_flag_triage_scope(msg.standard_folder, active_folder) {
                            msg.is_unread = !read;
                        }
                    }
                    detail.is_unread = detail.messages.iter().any(|m| m.is_unread);
                }
                self.apply_optimistic_mailbox_read(&thread_id, read);
                self.spawn_message_view_triage_task(account_id, thread_id, active_folder, action)
            }
            ThreadTriageAction::SetStarred(starred) => {
                if let Some(detail) = self.message_view.detail.as_mut() {
                    for msg in &mut detail.messages {
                        if is_in_flag_triage_scope(msg.standard_folder, active_folder) {
                            msg.is_starred = starred;
                        }
                    }
                    detail.is_starred = detail.messages.iter().any(|m| m.is_starred);
                }
                if !starred && self.mailbox.starred_only {
                    self.remove_optimistic_row(&thread_id);
                } else if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter_mut()
                    .find(|r| r.thread_id == thread_id)
                {
                    row.is_starred = starred;
                }
                self.spawn_message_view_triage_task(account_id, thread_id, active_folder, action)
            }
            ThreadTriageAction::ArchiveThreadInboxOnly
            | ThreadTriageAction::MoveToTrash
            | ThreadTriageAction::MarkNotJunk => {
                self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
                self.remove_optimistic_row(&thread_id);
                // Exit before spawning so `clear()` does not wipe `in_flight_triage`, and avoid
                // a pre-commit mailbox reload racing the async SQLite write.
                let restore_scroll = self.exit_message_view_without_reload();
                let triage_task = self.spawn_message_view_triage_task(
                    account_id,
                    thread_id,
                    active_folder,
                    action,
                );
                Task::batch([restore_scroll, triage_task])
            }
            ThreadTriageAction::ExpungeFromTrash => unreachable!(),
        }
    }

    fn spawn_message_view_triage_task(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        active_folder: StandardFolder,
        action: ThreadTriageAction,
    ) -> Task<Message> {
        self.message_view.in_flight_triage = self.message_view.in_flight_triage.saturating_add(1);
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.triage_thread(&account_id, &thread_id, active_folder, action)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            Message::ReadingViewTriageCompleted,
        )
    }

    pub(in crate::app) fn handle_message_view_triage_completed(
        &mut self,
        result: Result<TriageOutcome, String>,
    ) -> Task<Message> {
        self.message_view.in_flight_triage = self.message_view.in_flight_triage.saturating_sub(1);
        if self.shutting_down {
            return Task::none();
        }
        let is_err = result.is_err();
        if let Err(err) = result {
            self.error_banner = Some(err);
        }
        if self.message_view.in_flight_triage == 0 || is_err {
            if self.surface == ActiveSurface::MessageView {
                Task::batch([
                    self.reload_thread_detail_task(),
                    self.reload_mailbox_data_task(),
                ])
            } else {
                self.reload_mailbox_data_task()
            }
        } else {
            Task::none()
        }
    }

    fn apply_optimistic_mailbox_read(&mut self, thread_id: &ThreadId, read: bool) {
        let current_unread = self
            .mailbox
            .page
            .rows
            .iter()
            .find(|r| &r.thread_id == thread_id)
            .map(|r| r.is_unread);
        if let Some(was_unread) = current_unread
            && was_unread == read
        {
            if read && self.mailbox.unread_only {
                self.remove_optimistic_row(thread_id);
            } else {
                if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter_mut()
                    .find(|r| &r.thread_id == thread_id)
                {
                    row.is_unread = !read;
                }
                if read {
                    self.mailbox.page.unread_count =
                        self.mailbox.page.unread_count.saturating_sub(1);
                } else {
                    self.mailbox.page.unread_count =
                        self.mailbox.page.unread_count.saturating_add(1);
                }
            }
        }
    }

    fn start_quick_reply_for_thread(&mut self) -> Task<Message> {
        if self.shutting_down || self.surface != ActiveSurface::MessageView {
            return Task::none();
        }
        if self.message_view.quick_reply.opening_draft_id.is_some() {
            return self.spawn_quick_reply_load();
        }
        let has_source = self
            .message_view
            .detail
            .as_ref()
            .is_some_and(has_received_source);
        if !has_source {
            return Task::none();
        }
        if self.message_view.quick_reply.draft.is_some() || self.message_view.quick_reply.preparing
        {
            return Task::none();
        }
        self.spawn_quick_reply_get_or_create()
    }

    fn spawn_quick_reply_get_or_create(&mut self) -> Task<Message> {
        let Some(thread_id) = self.message_view.thread_id.clone() else {
            return Task::none();
        };
        let seq = self.message_view.quick_reply.seq.wrapping_add(1);
        self.message_view.quick_reply = QuickReplyState::new(seq);
        let minted = DraftId::new_v7();
        self.message_view.quick_reply.preparing = true;
        self.message_view.quick_reply.pending_draft_id = Some(minted.clone());
        let core = Arc::clone(&self.core);
        let id_for_task = minted.clone();
        Task::perform(
            async move {
                core.get_or_create_quick_reply_draft(id_for_task, thread_id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplyDraftCreated(seq, minted, result),
        )
    }

    fn spawn_quick_reply_load(&mut self) -> Task<Message> {
        let Some(draft_id) = self.message_view.quick_reply.opening_draft_id.clone() else {
            return Task::none();
        };
        let seq = self.message_view.quick_reply.seq;
        self.message_view.quick_reply.preparing = true;
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.load_draft(&id_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplyDraftLoaded(seq, draft_id, result),
        )
    }

    fn apply_quick_reply_draft(&mut self, draft: LocalDraft) -> DraftId {
        let draft_id = draft.draft_id.clone();
        let body = text_editor::Content::with_text(&draft.body_text);
        let state = &mut self.message_view.quick_reply;
        state.last_body_text = draft.body_text.clone();
        state.body = body;
        state.draft = Some(draft);
        state.user_edited = false;
        state.dirty = false;
        state.save_status = ComposerSaveStatus::Idle;
        state.preparing = false;
        state.pending_draft_id = None;
        state.opening_draft_id = None;
        draft_id
    }

    pub(in crate::app) fn handle_quick_reply_draft_created(
        &mut self,
        seq: u64,
        minted_id: DraftId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        let seq_matches = seq == self.message_view.quick_reply.seq;
        if self.shutting_down || !seq_matches || self.surface != ActiveSurface::MessageView {
            let mut discard = Task::none();
            if let Ok(draft) = result {
                if draft.draft_id == minted_id
                    && !self.message_view.quick_reply.user_edited
                    && !self.quick_reply_create_is_live(&draft)
                {
                    discard = self.spawn_quick_reply_exit_discard(draft.draft_id);
                }
            }
            if seq_matches {
                // The row landed while another surface was open. Reset so returning can retry.
                let state = &mut self.message_view.quick_reply;
                state.preparing = false;
                state.pending_draft_id = None;
            }
            return discard;
        }
        match result {
            Ok(draft) => {
                let origin = if self.message_view.quick_reply.pending_draft_id.as_ref()
                    == Some(&draft.draft_id)
                {
                    QuickReplyOrigin::New
                } else {
                    QuickReplyOrigin::Reopened
                };
                self.apply_quick_reply_draft(draft);
                self.message_view.quick_reply.origin = origin;
                self.error_banner = None;
                let Some(leave) = self.message_view.quick_reply.pending_leave.take() else {
                    return Task::none();
                };
                if origin == QuickReplyOrigin::New && !self.message_view.quick_reply.user_edited {
                    let Some(draft_id) = self.message_view.quick_reply.draft_id().cloned() else {
                        return self.execute_quick_reply_leave(leave);
                    };
                    return self.spawn_quick_reply_discard(draft_id, leave);
                }
                self.execute_quick_reply_leave(leave)
            }
            Err(err) => {
                let state = &mut self.message_view.quick_reply;
                state.preparing = false;
                state.pending_draft_id = None;
                state.pending_leave = None;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    /// A late create result is live only while Message View still owns the row.
    fn quick_reply_create_is_live(&self, draft: &LocalDraft) -> bool {
        !self.shutting_down
            && self.surface == ActiveSurface::MessageView
            && (self.message_view.quick_reply.draft_id() == Some(&draft.draft_id)
                || (self.message_view.thread_id.is_some()
                    && self.message_view.thread_id.as_ref() == draft.thread_id.as_ref()))
    }

    pub(in crate::app) fn handle_quick_reply_draft_loaded(
        &mut self,
        seq: u64,
        draft_id: DraftId,
        result: Result<Option<LocalDraft>, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.quick_reply.seq
        {
            return Task::none();
        }
        match result {
            Ok(Some(draft)) => {
                if draft.draft_kind == DraftKind::Composer {
                    self.clear_quick_reply();
                    return self.open_draft(draft.account_id, draft.draft_id);
                }
                if draft.thread_id.is_none() {
                    let account_id = draft.account_id.clone();
                    self.message_view.quick_reply.preparing = false;
                    self.message_view.quick_reply.opening_draft_id = None;
                    return self.spawn_orphan_quick_reply_promote(account_id, draft_id);
                }
                self.apply_quick_reply_draft(draft);
                self.message_view.quick_reply.origin = QuickReplyOrigin::Reopened;
                self.message_view.quick_reply.focus = Some(QuickReplyFocus::Body);
                let focus_task = self.focus_quick_reply_body();
                if let Some(leave) = self.message_view.quick_reply.pending_leave.take() {
                    return Task::batch([focus_task, self.execute_quick_reply_leave(leave)]);
                }
                focus_task
            }
            Ok(None) => {
                let exit = self.exit_message_view_to_mailbox();
                self.error_banner = Some(String::from("Draft not found"));
                exit
            }
            Err(err) => {
                let state = &mut self.message_view.quick_reply;
                state.preparing = false;
                state.opening_draft_id = None;
                state.pending_draft_id = None;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    fn focus_quick_reply_body(&self) -> Task<Message> {
        Task::batch([
            operation::focus(self.message_view.quick_reply.body_id.clone()),
            operation::scroll_to(
                self.message_view.scrollable_id.clone(),
                scrollable::AbsoluteOffset {
                    x: 0.0,
                    y: 1_000_000.0,
                },
            ),
        ])
    }

    pub(in crate::app) fn handle_quick_reply_body_action(
        &mut self,
        action: text_editor::Action,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.surface != ActiveSurface::MessageView
        {
            return Task::none();
        }
        let state = &mut self.message_view.quick_reply;
        if state.preparing
            || state.promoting
            || state.expand_pending
            || state.sending
            || state.draft.is_none()
        {
            return Task::none();
        }
        state.body.perform(action);
        let text = state.body.text();
        if text == state.last_body_text {
            return Task::none();
        }
        state.last_body_text = text;
        state.user_edited = true;
        state.dirty = true;
        state.save_status = ComposerSaveStatus::Dirty;
        state.save_seq = state.save_seq.wrapping_add(1);
        let Some(draft_id) = state.draft_id().cloned() else {
            return Task::none();
        };
        let seq = state.save_seq;
        Task::perform(
            async move {
                tokio::time::sleep(COMPOSER_DEBOUNCE).await;
            },
            move |_| Message::QuickReplyAutoSaveDue(draft_id, seq),
        )
    }

    pub(in crate::app) fn handle_quick_reply_auto_save_due(
        &mut self,
        draft_id: DraftId,
        seq: u64,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let state = &self.message_view.quick_reply;
        if state.draft_id() != Some(&draft_id)
            || state.save_seq != seq
            || state.preparing
            || !state.dirty
            || state.promoting
            || state.sending
        {
            return Task::none();
        }
        self.spawn_quick_reply_save(seq)
    }

    fn spawn_quick_reply_save(&mut self, seq: u64) -> Task<Message> {
        let Some(request) = quick_reply_save_request(&self.message_view.quick_reply) else {
            return Task::none();
        };
        let draft_id = request.draft_id.clone();
        self.message_view.quick_reply.save_status = ComposerSaveStatus::Saving;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.save_draft(request)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplySaved(draft_id, seq, result),
        )
    }

    pub(in crate::app) fn handle_quick_reply_saved(
        &mut self,
        draft_id: DraftId,
        seq: u64,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let state = &self.message_view.quick_reply;
        if state.draft_id() != Some(&draft_id) || state.save_seq != seq {
            return Task::none();
        }
        if state.sending {
            return Task::none();
        }
        match result {
            Ok(saved) => {
                if self.surface == ActiveSurface::MessageView {
                    self.error_banner = None;
                }
                let (expand, leave) = {
                    let state = &mut self.message_view.quick_reply;
                    state.draft = Some(saved);
                    state.dirty = false;
                    state.save_status = ComposerSaveStatus::Saved;
                    let expand = state.expand_pending;
                    state.expand_pending = false;
                    let leave = if expand {
                        None
                    } else {
                        state.pending_leave.take()
                    };
                    (expand, leave)
                };
                if expand {
                    if self.surface == ActiveSurface::MessageView {
                        return self.spawn_quick_reply_promote();
                    }
                    return Task::none();
                }
                if let Some(leave) = leave {
                    if self.surface == ActiveSurface::MessageView {
                        return self.execute_quick_reply_leave(leave);
                    }
                }
                Task::none()
            }
            Err(err) => {
                let state = &mut self.message_view.quick_reply;
                state.dirty = true;
                state.save_status = ComposerSaveStatus::Dirty;
                state.expand_pending = false;
                state.pending_leave = None;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(in crate::app) fn handle_quick_reply_expand(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.surface != ActiveSurface::MessageView
        {
            return Task::none();
        }
        let state = &mut self.message_view.quick_reply;
        if state.preparing
            || state.promoting
            || state.expand_pending
            || state.sending
            || state.draft.is_none()
        {
            return Task::none();
        }
        if state.dirty {
            state.expand_pending = true;
            let seq = state.save_seq;
            return self.spawn_quick_reply_save(seq);
        }
        self.spawn_quick_reply_promote()
    }

    pub(in crate::app) fn handle_quick_reply_send(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.surface != ActiveSurface::MessageView
        {
            return Task::none();
        }
        let state = &mut self.message_view.quick_reply;
        if state.preparing
            || state.promoting
            || state.expand_pending
            || state.pending_leave.is_some()
            || state.sending
            || state.save_status == ComposerSaveStatus::Saving
            || state.draft.is_none()
        {
            return Task::none();
        }
        let Some(request) = quick_reply_save_request(state) else {
            return Task::none();
        };
        let Some(draft_id) = state.draft_id().cloned() else {
            return Task::none();
        };
        state.sending = true;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.send_draft(request)
                    .await
                    .map(|_| ())
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplySent(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_quick_reply_sent(
        &mut self,
        draft_id: DraftId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.shutting_down || self.surface != ActiveSurface::MessageView {
            return Task::none();
        }
        if self.message_view.quick_reply.draft_id() != Some(&draft_id) {
            return Task::none();
        }
        match result {
            Ok(()) => {
                self.error_banner = None;
                self.clear_quick_reply();
                Task::batch([
                    self.reload_thread_detail_task(),
                    self.reload_mailbox_data_task(),
                ])
            }
            Err(err) => {
                self.message_view.quick_reply.sending = false;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    fn spawn_quick_reply_promote(&mut self) -> Task<Message> {
        let Some(draft_id) = self.message_view.quick_reply.draft_id().cloned() else {
            return Task::none();
        };
        self.message_view.quick_reply.promoting = true;
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.promote_quick_reply_to_composer(&id_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplyExpanded(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_quick_reply_expanded(
        &mut self,
        draft_id: DraftId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        if self.message_view.quick_reply.draft_id() != Some(&draft_id) {
            return Task::none();
        }
        match result {
            Ok(draft) => {
                self.error_banner = None;
                self.clear_quick_reply();
                self.open_draft_with_return(
                    draft.account_id,
                    draft.draft_id,
                    ActiveSurface::MessageView,
                )
            }
            Err(err) => {
                self.message_view.quick_reply.promoting = false;
                self.message_view.quick_reply.expand_pending = false;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    fn spawn_orphan_quick_reply_promote(
        &mut self,
        _account_id: AccountId,
        draft_id: DraftId,
    ) -> Task<Message> {
        self.message_view.quick_reply.promoting = true;
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.promote_quick_reply_to_composer(&id_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplyOrphanPromoted(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_quick_reply_orphan_promoted(
        &mut self,
        draft_id: DraftId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        let _ = draft_id;
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(draft) => {
                self.error_banner = None;
                let still_relevant = match self.surface {
                    ActiveSurface::MailboxList => true,
                    ActiveSurface::MessageView => self.message_view.quick_reply.promoting,
                    _ => false,
                };
                if still_relevant {
                    self.open_draft(draft.account_id, draft.draft_id)
                } else {
                    Task::none()
                }
            }
            Err(err) => {
                if self.surface == ActiveSurface::MessageView {
                    let exit = self.exit_message_view_to_mailbox();
                    self.error_banner = Some(err);
                    exit
                } else {
                    self.error_banner = Some(err);
                    Task::none()
                }
            }
        }
    }

    fn spawn_quick_reply_discard(
        &mut self,
        draft_id: DraftId,
        leave: QuickReplyLeave,
    ) -> Task<Message> {
        self.message_view.quick_reply.pending_leave = Some(leave);
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.discard_draft(&id_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::QuickReplyDiscarded(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_quick_reply_discarded(
        &mut self,
        draft_id: DraftId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        if self.message_view.quick_reply.draft_id() != Some(&draft_id) {
            return Task::none();
        }
        match result {
            Ok(()) => {
                self.error_banner = None;
                self.message_view.quick_reply.draft = None;
                self.message_view.quick_reply.dirty = false;
                match self.message_view.quick_reply.pending_leave.take() {
                    Some(leave) => self.execute_quick_reply_leave(leave),
                    None => Task::none(),
                }
            }
            Err(err) => {
                self.message_view.quick_reply.pending_leave = None;
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    fn flush_quick_reply_before(
        &mut self,
        leave: QuickReplyLeave,
        discard_unedited: bool,
    ) -> Option<Task<Message>> {
        if self.shutting_down || self.surface != ActiveSurface::MessageView {
            return None;
        }
        let state = &mut self.message_view.quick_reply;
        if state.pending_leave.is_some() || state.promoting || state.expand_pending || state.sending
        {
            return Some(Task::none());
        }
        if state.preparing {
            // Nothing is typed before the row loads, and a leave clears the request sequence,
            // so the in-flight create/discard resolves against a stale seq.
            return None;
        }
        if state.draft.is_none() {
            return None;
        }
        if state.dirty {
            state.pending_leave = Some(leave);
            let seq = state.save_seq;
            return Some(self.spawn_quick_reply_save(seq));
        }
        if discard_unedited && state.origin == QuickReplyOrigin::New && !state.user_edited {
            let Some(draft_id) = state.draft_id().cloned() else {
                return None;
            };
            return Some(self.spawn_quick_reply_discard(draft_id, leave));
        }
        None
    }

    fn execute_quick_reply_leave(&mut self, leave: QuickReplyLeave) -> Task<Message> {
        match leave {
            QuickReplyLeave::Back => self.exit_message_view_to_mailbox(),
            QuickReplyLeave::ThreadSwitch {
                account_id,
                thread_id,
            } => self.handle_open_thread(account_id, thread_id),
            QuickReplyLeave::Triage(action) => self.handle_message_view_triage_requested(action),
            QuickReplyLeave::MergeReload => {
                self.clear_quick_reply();
                Task::batch([
                    self.reload_thread_detail_task(),
                    self.reload_mailbox_data_task(),
                ])
            }
        }
    }

    fn clear_quick_reply(&mut self) {
        self.message_view.quick_reply.clear();
    }

    fn prepare_quick_reply_for_merge_reload(&mut self) -> Option<Task<Message>> {
        let state = &mut self.message_view.quick_reply;
        if state.pending_leave.is_some() || state.promoting || state.expand_pending || state.sending
        {
            return Some(Task::none());
        }
        if state.dirty {
            state.pending_leave = Some(QuickReplyLeave::MergeReload);
            let seq = state.save_seq;
            return Some(self.spawn_quick_reply_save(seq));
        }
        let discard_id = (state.origin == QuickReplyOrigin::New && !state.user_edited)
            .then(|| {
                state
                    .draft_id()
                    .or(state.pending_draft_id.as_ref())
                    .cloned()
            })
            .flatten();
        state.clear();
        discard_id.map(|draft_id| self.spawn_quick_reply_exit_discard(draft_id))
    }

    pub(in crate::app) fn handle_quick_reply_focus_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down || self.surface != ActiveSurface::MessageView {
            return Task::none();
        }
        let state = &mut self.message_view.quick_reply;
        if state.preparing || state.draft.is_none() || state.sending {
            return Task::none();
        }
        let order = [
            QuickReplyFocus::Body,
            QuickReplyFocus::Expand,
            QuickReplyFocus::Send,
        ];
        let next = match state.focus {
            Some(current) => match order.iter().position(|focus| *focus == current) {
                Some(index) => {
                    order[((index as isize) + delta).rem_euclid(order.len() as isize) as usize]
                }
                None if delta >= 0 => order[0],
                None => order[order.len() - 1],
            },
            None if delta >= 0 => order[0],
            None => order[order.len() - 1],
        };
        state.focus = Some(next);
        match next {
            QuickReplyFocus::Body => operation::focus(state.body_id.clone()),
            QuickReplyFocus::Expand | QuickReplyFocus::Send => {
                operation::focus(state.blur_id.clone())
            }
        }
    }

    pub(in crate::app) fn handle_quick_reply_clear_focus(&mut self) -> Task<Message> {
        let state = &mut self.message_view.quick_reply;
        state.focus = None;
        operation::focus(state.blur_id.clone())
    }

    pub(in crate::app) fn handle_quick_reply_activate_focus(&mut self) -> Task<Message> {
        match self.message_view.quick_reply.focus {
            Some(QuickReplyFocus::Expand) => self.handle_quick_reply_expand(),
            Some(QuickReplyFocus::Send) => self.handle_quick_reply_send(),
            _ => Task::none(),
        }
    }

    pub(in crate::app) fn handle_quick_reply_thread_merged(&mut self) -> Task<Message> {
        let deferred = self.prepare_quick_reply_for_merge_reload();
        let reload = Task::batch([
            self.reload_thread_detail_task(),
            self.reload_mailbox_data_task(),
        ]);
        match deferred {
            Some(task) => Task::batch([task, reload]),
            None => reload,
        }
    }
}

/// Save payload for the dock: mutable fields only, so reply headers and attachments stay intact.
pub(in crate::app) fn quick_reply_save_request(
    state: &QuickReplyState,
) -> Option<SaveDraftRequest> {
    let draft = state.draft.as_ref()?;
    Some(SaveDraftRequest {
        draft_id: draft.draft_id.clone(),
        account_id: draft.account_id.clone(),
        sender_identity_id: draft.sender_identity_id.clone(),
        to_addrs: draft.to_addrs.clone(),
        cc_addrs: draft.cc_addrs.clone(),
        bcc_addrs: draft.bcc_addrs.clone(),
        subject: draft.subject.clone(),
        body_text: state.body.text(),
    })
}

/// Maps Quick Reply keyboard navigation without intercepting text-editor input.
pub(in crate::app) fn map_quick_reply_key_event(
    event: iced::event::Event,
    status: iced::event::Status,
    _window_id: iced::window::Id,
) -> Option<Message> {
    use iced::keyboard;

    if status != iced::event::Status::Ignored {
        return None;
    }
    let iced::event::Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        return None;
    };
    if repeat || modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::Tab) => {
            let delta = if modifiers.shift() { -1 } else { 1 };
            Some(Message::QuickReplyFocusMove(delta))
        }
        keyboard::Key::Named(keyboard::key::Named::Escape) => Some(Message::QuickReplyClearFocus),
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
        | keyboard::Key::Character(" ") => Some(Message::QuickReplyActivateFocus),
        _ => None,
    }
}
