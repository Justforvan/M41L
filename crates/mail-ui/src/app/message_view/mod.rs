//! Focused single-canvas thread reading view state and MVU handlers.

mod attachments;
mod html_view;
mod view;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use iced::Task;
use iced::widget::{Id, operation, scrollable};
use mail_core::domain::{
    AccountId, AttachmentId, FetchedBodyDetail, MessageBodyState, MessageId, StandardFolder,
    ThreadDetail, ThreadId, ThreadTriageAction, TriageOutcome,
};
use mail_core::error::CoreError;
use mail_render::document::EmailDocumentSession;
use mail_render::links::{ValidatedLink, validate_hyperlink};

pub use self::attachments::{AttachmentActionError, AttachmentActionState};
pub use self::html_view::{MessageHtmlState, PreparedHtmlSession};
#[cfg(test)]
pub(in crate::app) use self::html_view::{
    prepare_html_session_blocking, run_with_panic_containment,
};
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

/// State owned by `ActiveSurface::MessageView`.
pub struct MessageViewState {
    pub account_id: Option<AccountId>,
    pub thread_id: Option<ThreadId>,
    pub folder: StandardFolder,
    pub detail: Option<ThreadDetail>,
    pub loading: bool,
    pub detail_seq: u64,
    pub auto_marked_read: bool,
    pub manual_unread_requested: bool,
    pub body_fetch_seq: u64,
    pub body_statuses: HashMap<MessageId, MessageBodyFetchStatus>,
    pub html_seq: u64,
    pub html_states: HashMap<MessageId, MessageHtmlState>,
    /// Ephemeral session-only opt-in set for remote images (never persisted to SQLite).
    pub allow_remote_images: HashSet<MessageId>,
    pub loading_remote_images: HashSet<MessageId>,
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
            manual_unread_requested: false,
            body_fetch_seq: 0,
            body_statuses: HashMap::new(),
            html_seq: 0,
            html_states: HashMap::new(),
            allow_remote_images: HashSet::new(),
            loading_remote_images: HashSet::new(),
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
        self.manual_unread_requested = false;
        self.body_fetch_seq = self.body_fetch_seq.wrapping_add(1);
        self.body_statuses.clear();
        self.html_seq = self.html_seq.wrapping_add(1);
        self.html_states.clear();
        self.allow_remote_images.clear();
        self.loading_remote_images.clear();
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
        let folder = self.mailbox.folder;
        self.mailbox.floating_menu = None;
        self.error_banner = None;
        self.surface = ActiveSurface::MessageView;

        self.message_view.account_id = Some(account_id.clone());
        self.message_view.thread_id = Some(thread_id.clone());
        self.message_view.folder = folder;
        self.message_view.detail = None;
        self.message_view.loading = true;
        self.message_view.auto_marked_read = false;
        self.message_view.manual_unread_requested = false;
        self.message_view.body_statuses.clear();
        self.message_view.body_fetch_seq = self.message_view.body_fetch_seq.wrapping_add(1);
        self.message_view.html_states.clear();
        self.message_view.html_seq = self.message_view.html_seq.wrapping_add(1);
        self.message_view.allow_remote_images.clear();
        self.message_view.loading_remote_images.clear();
        self.message_view.remote_images_seq = self.message_view.remote_images_seq.wrapping_add(1);
        self.message_view.plain_text_mode = false;
        self.message_view.browser_fallback_seq =
            self.message_view.browser_fallback_seq.wrapping_add(1);
        self.message_view.browser_fallback_notice = None;
        self.message_view.attachment_seq = self.message_view.attachment_seq.wrapping_add(1);
        self.message_view.attachment_states.clear();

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

    /// Returns from `MessageView` to `MailboxList`, preserving folder, scope, filters/search,
    /// and restoring the exact prior `scroll_offset_y`.
    pub(in crate::app) fn handle_back_from_message_view(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.exit_message_view_to_mailbox()
    }

    pub(in crate::app) fn exit_message_view_to_mailbox(&mut self) -> Task<Message> {
        let restore_scroll = self.exit_message_view_without_reload();
        Task::batch([restore_scroll, self.reload_mailbox_data_task()])
    }

    fn exit_message_view_without_reload(&mut self) -> Task<Message> {
        self.surface = ActiveSurface::MailboxList;
        self.message_view.clear();
        self.error_banner = None;
        operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            scrollable::AbsoluteOffset {
                x: 0.0,
                y: self.mailbox.scroll_offset_y,
            },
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
                let mut tasks = Vec::new();
                let folder = self.message_view.folder;

                // If opening from a state not already marked read in MailboxList, mark unread
                // messages in the active folder read once per thread open.
                if !self.message_view.auto_marked_read {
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
                Task::batch(tasks)
            }
            Ok(None) => self.exit_message_view_to_mailbox(),
            Err(err) => {
                tracing::error!(target: "mail_ui::message_view", "thread_detail_load_failed={err}");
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

    fn spawn_prepare_html_task(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
        raw_html: String,
        raw_plain: Option<String>,
    ) -> Task<Message> {
        self.message_view
            .html_states
            .insert(message_id.clone(), MessageHtmlState::Preparing);
        let seq = self.message_view.html_seq;
        let msg_for_cb = message_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                let cid_blobs = core
                    .load_inline_cid_blobs(&account_id, &message_id)
                    .await
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || {
                    html_view::prepare_html_session_blocking(raw_html, raw_plain, cid_blobs)
                })
                .await
                .unwrap_or(Err("html_blocking_task_panicked"))
            },
            move |res| Message::HtmlSessionPrepared(seq, msg_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_html_session_prepared(
        &mut self,
        seq: u64,
        message_id: MessageId,
        result: Result<EmailDocumentSession, &'static str>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.html_seq
        {
            return Task::none();
        }

        match result {
            Ok(session) => {
                self.message_view.html_states.insert(
                    message_id,
                    MessageHtmlState::Ready(Box::new(PreparedHtmlSession::new(session))),
                );
            }
            Err(_) => {
                let fallback = self
                    .message_view
                    .detail
                    .as_ref()
                    .and_then(|d| d.messages.iter().find(|m| m.message_id == message_id))
                    .map(|m| m.body_plain.clone())
                    .unwrap_or_default();
                self.message_view
                    .html_states
                    .insert(message_id, MessageHtmlState::DegradedPlain(fallback));
            }
        }
        Task::none()
    }

    /// Validates a clicked hyperlink via `mail_render::links::validate_hyperlink` (`url 2.5.7`):
    /// - `http`/`https` with non-empty host -> opens in system default browser via `open 5.4.5`.
    /// - `mailto:` -> records validated internal `OpenMailto` effect (`last_mailto_effect`).
    /// - All other schemes (`file:`, `javascript:`, `data:`, UNC, control chars) -> rejected silently.
    pub(in crate::app) fn handle_open_hyperlink(&mut self, raw_url: String) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        match validate_hyperlink(&raw_url) {
            Some(ValidatedLink::ExternalHttp(url)) => {
                self.open_external_url(&url);
            }
            Some(ValidatedLink::Mailto(target)) => {
                self.last_mailto_effect = Some(target);
            }
            None => {}
        }
        Task::none()
    }

    /// Opts in to loading remote images for one message in ephemeral session state and triggers
    /// `CoreHandle::fetch_remote_images`.
    pub(in crate::app) fn handle_load_remote_images(
        &mut self,
        message_id: MessageId,
    ) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || self.message_view.allow_remote_images.contains(&message_id)
            || self.message_view.loading_remote_images.contains(&message_id)
        {
            return Task::none();
        }
        let urls = match self.message_view.html_states.get(&message_id) {
            Some(MessageHtmlState::Ready(prepared)) => {
                prepared.session.remote_image_urls().to_vec()
            }
            _ => return Task::none(),
        };
        if urls.is_empty() {
            return Task::none();
        }

        self.message_view
            .loading_remote_images
            .insert(message_id.clone());
        let seq = self.message_view.remote_images_seq;
        let msg_for_cb = message_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.fetch_remote_images(urls)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::RemoteImagesLoaded(seq, msg_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_remote_images_loaded(
        &mut self,
        seq: u64,
        message_id: MessageId,
        result: Result<HashMap<String, Vec<u8>>, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.remote_images_seq
        {
            return Task::none();
        }
        self.message_view.loading_remote_images.remove(&message_id);

        match result {
            Ok(blobs) => {
                self.message_view
                    .allow_remote_images
                    .insert(message_id.clone());
                if let Some(MessageHtmlState::Ready(prepared)) =
                    self.message_view.html_states.get_mut(&message_id)
                {
                    prepared.set_remote_images(blobs);
                }
            }
            Err(err) => {
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    /// Toggles between sanitized HTML and local zero-network plain text without any network calls.
    pub(in crate::app) fn handle_toggle_plain_text_mode(&mut self) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || !self.message_view.has_html_messages()
        {
            return Task::none();
        }
        self.message_view.plain_text_mode = !self.message_view.plain_text_mode;
        Task::none()
    }

    /// Exports the latest HTML message in the viewed thread as a CSP-hardened snapshot in `tmp/`
    /// and opens it in the user's default browser in 1 click.
    pub(in crate::app) fn handle_open_in_browser(&mut self) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
        {
            return Task::none();
        }
        let Some((account_id, message_id, raw_html)) = self
            .message_view
            .detail
            .as_ref()
            .and_then(|detail| {
                detail.messages.iter().rev().find_map(|m| {
                    let html = m.raw_html.as_deref().filter(|h| !h.trim().is_empty())?;
                    Some((m.account_id.clone(), m.message_id.clone(), html.to_owned()))
                })
            })
        else {
            return Task::none();
        };

        self.message_view.browser_fallback_seq =
            self.message_view.browser_fallback_seq.wrapping_add(1);
        let seq = self.message_view.browser_fallback_seq;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.export_browser_fallback_html(&account_id, &message_id, raw_html)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::BrowserFallbackExported(seq, res),
        )
    }

    pub(in crate::app) fn handle_browser_fallback_exported(
        &mut self,
        seq: u64,
        result: Result<PathBuf, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.browser_fallback_seq
        {
            return Task::none();
        }
        match result {
            Ok(path) => {
                if self.open_local_path(&path) {
                    self.message_view.browser_fallback_notice =
                        Some(BROWSER_FALLBACK_NOTICE.to_owned());
                } else {
                    self.error_banner = Some(String::from("Unable to open browser."));
                }
            }
            Err(err) => {
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    pub(in crate::app) fn handle_dismiss_browser_fallback_notice(&mut self) -> Task<Message> {
        self.message_view.browser_fallback_notice = None;
        Task::none()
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
}
