//! Full-width plain-text Composer state, debounced auto-save, draft reopening, and attachment rows.

mod view;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::{Id, operation, text_editor};
use iced::{Task, window};
use mail_core::domain::{
    AccountId, AttachmentId, DraftAttachment, DraftId, DraftPrefill, LocalDraft, SaveDraftRequest,
    SenderIdentityId, ThreadId,
};

use crate::app::{ActiveSurface, AppState, Message, format_user_error};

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

impl AppState {
    pub(in crate::app) fn open_composer(
        &mut self,
        account_id: Option<AccountId>,
        prefill: DraftPrefill,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let account_id = account_id.or_else(|| {
            self.active_account()
                .map(|account| account.account_id.clone())
        });
        let Some(account_id) = account_id else {
            self.error_banner = Some(String::from("No account available"));
            return Task::none();
        };

        let return_to = match self.surface {
            ActiveSurface::MessageView => ActiveSurface::MessageView,
            _ => ActiveSurface::MailboxList,
        };
        let draft_id = DraftId::new_v7();
        self.error_banner = None;
        self.composer = Some(ComposerState::new(
            draft_id.clone(),
            account_id.clone(),
            return_to,
            ComposerOrigin::New,
        ));
        self.surface = ActiveSurface::Composer;

        let core = Arc::clone(&self.core);
        let create_id = draft_id.clone();
        Task::perform(
            async move {
                core.create_draft(create_id.clone(), Some(account_id), prefill)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerDraftCreated(draft_id, result),
        )
    }

    pub(in crate::app) fn open_draft(
        &mut self,
        account_id: AccountId,
        draft_id: DraftId,
    ) -> Task<Message> {
        self.open_draft_with_return(account_id, draft_id, ActiveSurface::MailboxList)
    }

    pub(in crate::app) fn open_draft_with_return(
        &mut self,
        account_id: AccountId,
        draft_id: DraftId,
        return_to: ActiveSurface,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.error_banner = None;
        self.composer = Some(ComposerState::new(
            draft_id.clone(),
            account_id,
            return_to,
            ComposerOrigin::Reopened,
        ));
        self.surface = ActiveSurface::Composer;

        let core = Arc::clone(&self.core);
        let load_id = draft_id.clone();
        Task::perform(
            async move {
                core.load_draft(&load_id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerDraftLoaded(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_composer_draft_created(
        &mut self,
        draft_id: DraftId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            let unedited = self
                .composer
                .as_ref()
                .is_some_and(|composer| !composer.user_edited);
            return if unedited {
                self.discard_stale_draft_if_created(draft_id, result)
            } else {
                Task::none()
            };
        }
        let Some(composer) = self.composer.as_ref() else {
            return self.discard_stale_draft_if_created(draft_id, result);
        };
        if composer.draft_id != draft_id
            || self.surface != ActiveSurface::Composer
            || composer.discarding
        {
            return self.discard_stale_draft_if_created(draft_id, result);
        }

        match result {
            Ok(draft) => {
                let preserve = self
                    .composer
                    .as_ref()
                    .is_some_and(|composer| composer.user_edited);
                self.apply_composer_draft(draft, preserve);
                self.error_banner = None;
                if let Some(composer) = self.composer.as_mut() {
                    composer.preparing = false;
                    composer.origin = ComposerOrigin::New;
                    if composer.dirty {
                        let seq = composer.save_seq;
                        let id = composer.draft_id.clone();
                        return Task::perform(
                            async move {
                                tokio::time::sleep(COMPOSER_DEBOUNCE).await;
                            },
                            move |_| Message::ComposerAutoSaveDue(id, seq),
                        );
                    }
                }
                Task::none()
            }
            Err(err) => {
                self.error_banner = Some(err);
                self.leave_composer_after_failure()
            }
        }
    }

    pub(in crate::app) fn handle_composer_draft_loaded(
        &mut self,
        draft_id: DraftId,
        result: Result<Option<LocalDraft>, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.draft_id != draft_id
            || self.surface != ActiveSurface::Composer
            || composer.discarding
        {
            return Task::none();
        }

        match result {
            Ok(Some(draft)) => {
                let preserve = self
                    .composer
                    .as_ref()
                    .is_some_and(|composer| composer.user_edited);
                self.apply_composer_draft(draft, preserve);
                self.error_banner = None;
                if let Some(composer) = self.composer.as_mut() {
                    composer.preparing = false;
                    composer.origin = ComposerOrigin::Reopened;
                    if !composer.user_edited {
                        composer.dirty = false;
                        composer.save_status = ComposerSaveStatus::Idle;
                    }
                    if composer.dirty {
                        let seq = composer.save_seq;
                        let id = composer.draft_id.clone();
                        return Task::perform(
                            async move {
                                tokio::time::sleep(COMPOSER_DEBOUNCE).await;
                            },
                            move |_| Message::ComposerAutoSaveDue(id, seq),
                        );
                    }
                }
                Task::none()
            }
            Ok(None) => {
                self.error_banner = Some(String::from("Draft not found"));
                self.leave_composer_after_failure()
            }
            Err(err) => {
                self.error_banner = Some(err);
                self.leave_composer_after_failure()
            }
        }
    }

    pub(in crate::app) fn handle_composer_body_action(
        &mut self,
        action: text_editor::Action,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        composer.body.perform(action);
        let text = composer.body.text();
        if text == composer.last_body_text {
            return Task::none();
        }
        composer.last_body_text = text;
        composer.body_touched = true;
        self.mark_composer_edit()
    }

    pub(in crate::app) fn handle_composer_field_changed(
        &mut self,
        field: ComposerField,
        value: String,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        match field {
            ComposerField::To => {
                composer.to_text = value;
                composer.to_touched = true;
            }
            ComposerField::Cc => {
                composer.cc_text = value;
                composer.cc_touched = true;
            }
            ComposerField::Bcc => {
                composer.bcc_text = value;
                composer.bcc_touched = true;
            }
            ComposerField::Subject => {
                composer.subject = value;
                composer.subject_touched = true;
            }
        }
        self.mark_composer_edit()
    }

    pub(in crate::app) fn handle_composer_identity_selected(
        &mut self,
        identity_id: SenderIdentityId,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        if composer.from_identity.as_ref() == Some(&identity_id) {
            return Task::none();
        }
        composer.from_identity = Some(identity_id);
        composer.identity_touched = true;
        self.mark_composer_edit()
    }

    pub(in crate::app) fn handle_composer_toggle_cc(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        composer.show_cc = !composer.show_cc;
        if !composer.show_cc && composer.focus == Some(ComposerFocus::Cc) {
            composer.focus = None;
        }
        Task::none()
    }

    pub(in crate::app) fn handle_composer_toggle_bcc(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        composer.show_bcc = !composer.show_bcc;
        if !composer.show_bcc && composer.focus == Some(ComposerFocus::Bcc) {
            composer.focus = None;
        }
        Task::none()
    }

    pub(in crate::app) fn handle_composer_focus_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        let order = composer_focus_order(composer);
        if order.is_empty() {
            return Task::none();
        }
        let len = order.len() as isize;
        let next = match composer.focus {
            Some(current) => match order.iter().position(|focus| *focus == current) {
                Some(index) => order[((index as isize) + delta).rem_euclid(len) as usize],
                None if delta >= 0 => order[0],
                None => order[order.len() - 1],
            },
            None if delta >= 0 => order[0],
            None => order[order.len() - 1],
        };
        if let Some(composer) = self.composer.as_mut() {
            composer.focus = Some(next);
        }
        self.composer_focus_task(next)
    }

    pub(in crate::app) fn handle_composer_activate_focus(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.sending {
            return Task::none();
        }
        let Some(focus) = composer.focus else {
            return Task::none();
        };
        if composer.preparing && focus != ComposerFocus::Back {
            return Task::none();
        }

        match focus {
            ComposerFocus::Back => self.handle_composer_back(),
            ComposerFocus::From => self.cycle_composer_identity(),
            ComposerFocus::CcToggle => self.handle_composer_toggle_cc(),
            ComposerFocus::BccToggle => self.handle_composer_toggle_bcc(),
            ComposerFocus::AttachmentRemove(index) => {
                let attachment_id = self
                    .composer
                    .as_ref()
                    .and_then(|composer| composer.attachments.get(index))
                    .map(|attachment| attachment.attachment_id.clone());
                match attachment_id {
                    Some(attachment_id) => self.handle_composer_remove_attachment(attachment_id),
                    None => Task::none(),
                }
            }
            ComposerFocus::Attach => self.handle_composer_attach_requested(),
            ComposerFocus::Discard => self.handle_composer_discard(),
            ComposerFocus::Send => self.handle_composer_send(),
            ComposerFocus::To
            | ComposerFocus::Cc
            | ComposerFocus::Bcc
            | ComposerFocus::Subject
            | ComposerFocus::Body => Task::none(),
        }
    }

    pub(in crate::app) fn handle_composer_clear_focus(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        composer.focus = None;
        operation::focus(composer.blur_id.clone())
    }

    fn cycle_composer_identity(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        let account_id = composer.account_id.clone();
        let current = composer.from_identity.clone();
        let Some(account) = self
            .snapshot
            .accounts
            .iter()
            .find(|account| account.account_id == account_id)
        else {
            return Task::none();
        };
        if account.sender_identities.is_empty() {
            return Task::none();
        }
        let next_index = current
            .and_then(|identity_id| {
                account
                    .sender_identities
                    .iter()
                    .position(|identity| identity.identity_id == identity_id)
            })
            .map(|index| (index + 1) % account.sender_identities.len())
            .unwrap_or(0);
        let next_identity = account.sender_identities[next_index].identity_id.clone();
        self.handle_composer_identity_selected(next_identity)
    }

    fn composer_focus_task(&self, focus: ComposerFocus) -> Task<Message> {
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        let id = match focus {
            ComposerFocus::To => composer.to_input_id.clone(),
            ComposerFocus::Cc if composer.show_cc => composer.cc_input_id.clone(),
            ComposerFocus::Bcc if composer.show_bcc => composer.bcc_input_id.clone(),
            ComposerFocus::Subject => composer.subject_input_id.clone(),
            ComposerFocus::Body => composer.body_id.clone(),
            // Focusing an unattached id unfocuses every focusable field on the tree.
            _ => composer.blur_id.clone(),
        };
        operation::focus(id)
    }

    fn mark_composer_edit(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        composer.user_edited = true;
        composer.dirty = true;
        composer.save_status = ComposerSaveStatus::Dirty;
        composer.save_seq = composer.save_seq.wrapping_add(1);
        let draft_id = composer.draft_id.clone();
        let seq = composer.save_seq;
        Task::perform(
            async move {
                tokio::time::sleep(COMPOSER_DEBOUNCE).await;
            },
            move |_| Message::ComposerAutoSaveDue(draft_id, seq),
        )
    }

    pub(in crate::app) fn handle_composer_auto_save_due(
        &mut self,
        draft_id: DraftId,
        seq: u64,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.draft_id != draft_id
            || composer.save_seq != seq
            || composer.preparing
            || !composer.dirty
            || composer.discarding
            || composer.sending
        {
            return Task::none();
        }
        self.spawn_composer_save(seq)
    }

    fn spawn_composer_save(&mut self, seq: u64) -> Task<Message> {
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        let Some(request) = composer_save_request(composer) else {
            return Task::none();
        };
        let draft_id = composer.draft_id.clone();
        composer.save_status = ComposerSaveStatus::Saving;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.save_draft(request)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerSaved(draft_id, seq, result),
        )
    }

    pub(in crate::app) fn handle_composer_saved(
        &mut self,
        draft_id: DraftId,
        seq: u64,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.draft_id != draft_id || seq != composer.save_seq {
            return Task::none();
        }
        if composer.sending {
            return Task::none();
        }

        match result {
            Ok(_) => {
                self.error_banner = None;
                composer.dirty = false;
                composer.save_status = ComposerSaveStatus::Saved;
                if composer.pending_exit {
                    composer.pending_exit = false;
                    return self.leave_composer_to_return();
                }
            }
            Err(err) => {
                composer.save_status = ComposerSaveStatus::Dirty;
                composer.dirty = true;
                composer.pending_exit = false;
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    pub(in crate::app) fn handle_composer_send(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.surface != ActiveSurface::Composer {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing
            || composer.sending
            || composer.discarding
            || composer.attachment_ops > 0
            || composer.save_status == ComposerSaveStatus::Saving
        {
            return Task::none();
        }
        let Some(request) = composer_save_request(composer) else {
            return Task::none();
        };
        let draft_id = composer.draft_id.clone();
        composer.sending = true;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.send_draft(request)
                    .await
                    .map(|_| ())
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerSent(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_composer_sent(
        &mut self,
        draft_id: DraftId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.shutting_down || self.surface != ActiveSurface::Composer {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.draft_id != draft_id {
            return Task::none();
        }
        match result {
            Ok(()) => {
                self.error_banner = None;
                self.leave_composer_to_return()
            }
            Err(err) => {
                if let Some(composer) = self.composer.as_mut() {
                    composer.sending = false;
                }
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(in crate::app) fn handle_composer_back(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        let preparing = composer.preparing;
        let origin = composer.origin;
        let user_edited = composer.user_edited;
        let dirty = composer.dirty;
        let discarding = composer.discarding;
        let sending = composer.sending;
        let pending_exit = composer.pending_exit;
        let draft_id = composer.draft_id.clone();
        let seq = composer.save_seq;

        if pending_exit || discarding || sending {
            return Task::none();
        }

        if preparing {
            if dirty {
                if let Some(composer) = self.composer.as_mut() {
                    composer.pending_exit = true;
                }
                return self.spawn_composer_save(seq);
            }
            return self.leave_composer_to_return();
        }
        if origin == ComposerOrigin::New && !user_edited {
            let core = Arc::clone(&self.core);
            if let Some(composer) = self.composer.as_mut() {
                composer.pending_exit = true;
            }
            let id_for_task = draft_id.clone();
            return Task::perform(
                async move {
                    core.discard_draft(&id_for_task)
                        .await
                        .map_err(|err| format_user_error(&err))
                },
                move |result| Message::ComposerDiscarded(draft_id, true, result),
            );
        }
        if !dirty {
            return self.leave_composer_to_return();
        }
        if let Some(composer) = self.composer.as_mut() {
            composer.pending_exit = true;
        }
        self.spawn_composer_save(seq)
    }

    pub(in crate::app) fn handle_composer_discard(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.preparing {
            if composer.origin == ComposerOrigin::New {
                return self.leave_composer_to_return();
            }
        }
        if composer.discarding || composer.sending {
            return Task::none();
        }
        let draft_id = composer.draft_id.clone();
        if let Some(composer) = self.composer.as_mut() {
            composer.discarding = true;
        }
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.discard_draft(&id_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerDiscarded(draft_id, true, result),
        )
    }

    pub(in crate::app) fn handle_composer_discarded(
        &mut self,
        draft_id: DraftId,
        exit: bool,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(composer) = self.composer.as_ref() else {
            return Task::none();
        };
        if composer.draft_id != draft_id {
            return Task::none();
        }

        match result {
            Ok(()) => {
                self.error_banner = None;
                if exit {
                    self.leave_composer_to_return()
                } else if let Some(composer) = self.composer.as_mut() {
                    composer.discarding = false;
                    Task::none()
                } else {
                    Task::none()
                }
            }
            Err(err) => {
                self.error_banner = Some(err);
                if let Some(composer) = self.composer.as_mut() {
                    composer.discarding = false;
                    composer.pending_exit = false;
                }
                Task::none()
            }
        }
    }

    pub(in crate::app) fn handle_composer_attach_requested(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.discarding || composer.sending {
            return Task::none();
        }
        composer.attachment_seq = composer.attachment_seq.wrapping_add(1);
        let draft_id = composer.draft_id.clone();
        let seq = composer.attachment_seq;
        Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .pick_file()
                    .await
                    .map(|handle| handle.path().to_path_buf())
            },
            move |path| Message::ComposerAttachmentPicked(draft_id, seq, path),
        )
    }

    pub(in crate::app) fn handle_composer_attachment_picked(
        &mut self,
        draft_id: DraftId,
        seq: u64,
        path: Option<PathBuf>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.draft_id != draft_id
            || composer.attachment_seq != seq
            || composer.preparing
            || composer.sending
        {
            return Task::none();
        }
        let Some(path) = path else {
            return Task::none();
        };
        composer.attachment_ops += 1;
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        Task::perform(
            async move {
                core.add_draft_attachment_from_path(&id_for_task, path)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerAttachmentAdded(draft_id, seq, result),
        )
    }

    pub(in crate::app) fn handle_composer_attachment_added(
        &mut self,
        draft_id: DraftId,
        seq: u64,
        result: Result<DraftAttachment, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.draft_id != draft_id {
            return Task::none();
        }
        let _ = seq;
        composer.attachment_ops = composer.attachment_ops.saturating_sub(1);
        match result {
            Ok(attachment) => {
                if !composer
                    .attachments
                    .iter()
                    .any(|existing| existing.attachment_id == attachment.attachment_id)
                {
                    composer.attachments.push(attachment);
                }
                composer.user_edited = true;
                composer.dirty = true;
                composer.save_status = ComposerSaveStatus::Dirty;
                composer.save_seq = composer.save_seq.wrapping_add(1);
                let id = composer.draft_id.clone();
                let seq = composer.save_seq;
                Task::perform(
                    async move {
                        tokio::time::sleep(COMPOSER_DEBOUNCE).await;
                    },
                    move |_| Message::ComposerAutoSaveDue(id, seq),
                )
            }
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(in crate::app) fn handle_composer_remove_attachment(
        &mut self,
        attachment_id: AttachmentId,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.preparing || composer.sending {
            return Task::none();
        }
        composer.attachment_ops += 1;
        let draft_id = composer.draft_id.clone();
        let seq = composer.attachment_seq;
        let core = Arc::clone(&self.core);
        let id_for_task = draft_id.clone();
        let attachment_for_task = attachment_id.clone();
        Task::perform(
            async move {
                core.remove_draft_attachment(&id_for_task, &attachment_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::ComposerAttachmentRemoved(draft_id, seq, attachment_id, result),
        )
    }

    pub(in crate::app) fn handle_composer_attachment_removed(
        &mut self,
        draft_id: DraftId,
        seq: u64,
        attachment_id: AttachmentId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(composer) = self.composer.as_mut() else {
            return Task::none();
        };
        if composer.draft_id != draft_id {
            return Task::none();
        }
        let _ = seq;
        composer.attachment_ops = composer.attachment_ops.saturating_sub(1);
        match result {
            Ok(()) => {
                composer
                    .attachments
                    .retain(|attachment| attachment.attachment_id != attachment_id);
                if let Some(ComposerFocus::AttachmentRemove(index)) = composer.focus
                    && index >= composer.attachments.len()
                {
                    composer.focus = None;
                }
                composer.user_edited = true;
                composer.dirty = true;
                composer.save_status = ComposerSaveStatus::Dirty;
                composer.save_seq = composer.save_seq.wrapping_add(1);
                let id = composer.draft_id.clone();
                let seq = composer.save_seq;
                Task::perform(
                    async move {
                        tokio::time::sleep(COMPOSER_DEBOUNCE).await;
                    },
                    move |_| Message::ComposerAutoSaveDue(id, seq),
                )
            }
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    fn apply_composer_draft(&mut self, draft: LocalDraft, preserve_edits: bool) {
        let fallback_identity = self
            .snapshot
            .accounts
            .iter()
            .find(|account| account.account_id == draft.account_id)
            .and_then(|account| {
                account
                    .sender_identities
                    .iter()
                    .find(|identity| identity.is_default)
                    .or_else(|| account.sender_identities.first())
            })
            .map(|identity| identity.identity_id.clone());

        let Some(composer) = self.composer.as_mut() else {
            return;
        };
        composer.draft_id = draft.draft_id;
        composer.account_id = draft.account_id;
        composer.thread_id = draft.thread_id;
        if !preserve_edits || !composer.identity_touched {
            composer.from_identity = draft
                .sender_identity_id
                .or_else(|| fallback_identity.clone());
        }
        if !preserve_edits || !composer.to_touched {
            composer.to_text = draft.to_addrs.join(", ");
            composer.to_touched = false;
        }
        if !preserve_edits || !composer.cc_touched {
            composer.cc_text = draft.cc_addrs.join(", ");
            composer.show_cc = !composer.cc_text.is_empty() || composer.show_cc;
            composer.cc_touched = false;
        }
        if !preserve_edits || !composer.bcc_touched {
            composer.bcc_text = draft.bcc_addrs.join(", ");
            composer.show_bcc = !composer.bcc_text.is_empty() || composer.show_bcc;
            composer.bcc_touched = false;
        }
        if !preserve_edits || !composer.subject_touched {
            composer.subject = draft.subject;
            composer.subject_touched = false;
        }
        if !preserve_edits || !composer.body_touched {
            composer.last_body_text = draft.body_text.clone();
            composer.body = text_editor::Content::with_text(&draft.body_text);
            composer.body_touched = false;
        }
        if !preserve_edits {
            composer.attachments = draft.attachments;
        } else {
            for attachment in draft.attachments {
                if !composer
                    .attachments
                    .iter()
                    .any(|existing| existing.attachment_id == attachment.attachment_id)
                {
                    composer.attachments.push(attachment);
                }
            }
        }
    }

    pub(in crate::app) fn leave_composer_to_return(&mut self) -> Task<Message> {
        let Some(composer) = self.composer.take() else {
            return Task::none();
        };
        self.surface = composer.return_to;
        match composer.return_to {
            ActiveSurface::MessageView => Task::batch([
                self.reload_thread_detail_task(),
                self.reload_mailbox_data_task(),
            ]),
            ActiveSurface::MailboxList => self.reload_mailbox_data_task(),
            _ => Task::none(),
        }
    }

    fn leave_composer_after_failure(&mut self) -> Task<Message> {
        self.leave_composer_to_return()
    }

    fn discard_stale_draft_if_created(
        &self,
        draft_id: DraftId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        if result.is_ok() {
            let core = Arc::clone(&self.core);
            return Task::perform(
                async move {
                    let _ = core.discard_draft(&draft_id).await;
                },
                |_| Message::ComposerStaleDiscardFinished,
            );
        }
        Task::none()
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

fn composer_focus_order(composer: &ComposerState) -> Vec<ComposerFocus> {
    if composer.preparing {
        return vec![ComposerFocus::Back];
    }

    let mut order = vec![
        ComposerFocus::Back,
        ComposerFocus::From,
        ComposerFocus::To,
        ComposerFocus::CcToggle,
    ];
    if composer.show_cc {
        order.push(ComposerFocus::Cc);
    }
    order.push(ComposerFocus::BccToggle);
    if composer.show_bcc {
        order.push(ComposerFocus::Bcc);
    }
    order.push(ComposerFocus::Subject);
    order.push(ComposerFocus::Body);
    order.extend((0..composer.attachments.len()).map(ComposerFocus::AttachmentRemove));
    order.push(ComposerFocus::Attach);
    order.push(ComposerFocus::Discard);
    order.push(ComposerFocus::Send);
    order
}

/// Maps Composer keyboard navigation without intercepting text-editor input.
pub(in crate::app) fn map_composer_key_event(
    event: Event,
    status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    if status != event::Status::Ignored {
        return None;
    }
    let Event::Keyboard(keyboard::Event::KeyPressed {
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
            Some(Message::ComposerFocusMove(if modifiers.shift() {
                -1
            } else {
                1
            }))
        }
        keyboard::Key::Named(keyboard::key::Named::Escape) => Some(Message::ComposerClearFocus),
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
        | keyboard::Key::Character(" ") => Some(Message::ComposerActivateFocus),
        _ => None,
    }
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
