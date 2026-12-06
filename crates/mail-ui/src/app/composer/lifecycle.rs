use std::sync::Arc;

use iced::Task;
use mail_core::domain::{DraftPrefill, LocalDraft};

use crate::app::{AppState, Message, format_user_error};

use super::*;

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
                let pending_exit = composer.pending_exit;
                composer.pending_exit = false;
                if pending_exit || self.deep_link_open.is_some() {
                    return self.leave_composer_and_open_deep_link();
                }
            }
            Err(err) => {
                self.deep_link_open = None;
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
        self.deep_link_open = None;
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
            return self.leave_composer_and_open_deep_link();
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
            return self.leave_composer_and_open_deep_link();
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
                    self.leave_composer_and_open_deep_link()
                } else if let Some(composer) = self.composer.as_mut() {
                    composer.discarding = false;
                    Task::none()
                } else {
                    Task::none()
                }
            }
            Err(err) => {
                self.deep_link_open = None;
                self.error_banner = Some(err);
                if let Some(composer) = self.composer.as_mut() {
                    composer.discarding = false;
                    composer.pending_exit = false;
                }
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
        self.deep_link_open = None;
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
