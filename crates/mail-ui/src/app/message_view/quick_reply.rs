use std::sync::Arc;

use iced::Task;
use iced::widget::{Id, operation, scrollable, text_editor};
use mail_core::domain::{
    AccountId, DraftId, DraftKind, LocalDraft, SaveDraftRequest, StandardFolder, ThreadId,
    ThreadTriageAction,
};

use super::has_received_source;
use crate::app::composer::{COMPOSER_DEBOUNCE, ComposerSaveStatus};
use crate::app::{ActiveSurface, AppState, Message, format_user_error};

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
        folder: StandardFolder,
        preserve_modal: bool,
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
    pub(super) fn new(seq: u64) -> Self {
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

    pub(super) fn clear(&mut self) {
        let seq = self.seq.wrapping_add(1);
        *self = Self::new(seq);
    }

    pub(in crate::app) fn draft_id(&self) -> Option<&DraftId> {
        self.draft.as_ref().map(|draft| &draft.draft_id)
    }
}

impl AppState {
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

    pub(super) fn spawn_quick_reply_exit_discard(&self, draft_id: DraftId) -> Task<Message> {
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

    pub(super) fn start_quick_reply_for_thread(&mut self) -> Task<Message> {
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
        if self.shutting_down {
            return Task::none();
        }
        if self.message_view.quick_reply.draft_id() != Some(&draft_id) {
            return Task::none();
        }
        if self.surface != ActiveSurface::MessageView {
            self.message_view.quick_reply.sending = false;
            match result {
                Ok(()) => self.clear_quick_reply(),
                Err(err) => self.error_banner = Some(err),
            }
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
                if self.surface != ActiveSurface::MessageView || self.composer.is_some() {
                    self.clear_quick_reply();
                    return self.reload_mailbox_data_task();
                }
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

    pub(super) fn spawn_orphan_quick_reply_promote(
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
                let pending_leave = self.message_view.quick_reply.pending_leave.take();
                if self.surface != ActiveSurface::MessageView {
                    return Task::none();
                }
                match pending_leave {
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

    pub(super) fn flush_quick_reply_before(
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
                folder,
                preserve_modal,
            } => self.handle_open_thread(account_id, thread_id, folder, preserve_modal),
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
