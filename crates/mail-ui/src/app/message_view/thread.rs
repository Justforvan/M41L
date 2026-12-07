use std::sync::Arc;

use iced::Task;
use iced::widget::{operation, scrollable};
use mail_core::domain::{
    AccountId, FetchedBodyDetail, MessageBodyState, MessageId, StandardFolder, ThreadDetail,
    ThreadId, ThreadTriageAction, TriageOutcome,
};
use mail_core::error::CoreError;

use super::{BodyFetchError, MessageBodyFetchStatus, QuickReplyLeave, QuickReplyOrigin};
use crate::app::{ActiveSurface, AppState, Message, format_user_error};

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
        folder: StandardFolder,
        preserve_modal: bool,
    ) -> Task<Message> {
        if self.shutting_down
            || (!preserve_modal && self.modal.is_some())
            || self.onboarding_saving()
        {
            return Task::none();
        }
        if self.surface == ActiveSurface::MessageView
            && let Some(task) = self.flush_quick_reply_before(
                QuickReplyLeave::ThreadSwitch {
                    account_id: account_id.clone(),
                    thread_id: thread_id.clone(),
                    folder,
                    preserve_modal,
                },
                true,
            )
        {
            return task;
        }
        self.mailbox.floating_menu = None;
        self.error_banner = None;
        self.surface = ActiveSurface::MessageView;
        self.surface_focus = None;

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
        self.surface_focus = None;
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
                if !self.message_view.auto_marked_read && !self.message_view.suppress_auto_mark_read
                {
                    self.message_view.auto_marked_read = true;
                    let has_folder_unread = folder != StandardFolder::Drafts
                        && detail.messages.iter().any(|m| {
                            m.is_unread && is_in_flag_triage_scope(m.standard_folder, folder)
                        });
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
                    } else if !self
                        .message_view
                        .body_statuses
                        .contains_key(&msg.message_id)
                    {
                        tasks.push(
                            self.spawn_fetch_body_task(
                                msg.account_id.clone(),
                                msg.message_id.clone(),
                            ),
                        );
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
                    if let Some(raw_html) = msg.raw_html.as_deref().filter(|h| !h.trim().is_empty())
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
                    return self
                        .spawn_prepare_html_task(account_id, message_id, raw_html, raw_plain);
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

    pub(in crate::app) fn handle_message_view_triage_requested(
        &mut self,
        action: ThreadTriageAction,
    ) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView || self.shutting_down || self.modal.is_some()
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
            || (action == ThreadTriageAction::MoveToTrash
                && active_folder == StandardFolder::Trash);
        let exits_immediately = matches!(
            action,
            ThreadTriageAction::ArchiveThreadInboxOnly
                | ThreadTriageAction::MoveToTrash
                | ThreadTriageAction::MarkNotJunk
        ) && !opens_modal;
        if (opens_modal || exits_immediately)
            && let Some(task) =
                self.flush_quick_reply_before(QuickReplyLeave::Triage(action), exits_immediately)
        {
            return task;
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
