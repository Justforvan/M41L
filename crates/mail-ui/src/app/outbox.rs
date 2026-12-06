//! Outbox banner actions: manual retry (with the Uncertain duplicate guard), edit-to-draft, discard.

use std::sync::Arc;

use iced::Task;
use mail_core::domain::{LocalDraft, OutboxId, OutboxItem, OutboxState};

use super::modal::{ConfirmationModal, FocusTarget};
use super::{ActiveSurface, AppState, Message, format_user_error};

impl AppState {
    /// Oldest non-Sent item drives the single progressive banner; `None` keeps zero chrome.
    pub(in crate::app) fn oldest_unsent_outbox(&self) -> Option<&OutboxItem> {
        self.snapshot
            .outbox_items
            .iter()
            .find(|item| matches!(item.state, OutboxState::Failed | OutboxState::Uncertain))
    }

    /// A locally failed persist must not resend over SMTP; it is repaired by Edit or Discard.
    pub(in crate::app) fn outbox_retry_allowed(item: &OutboxItem) -> bool {
        !(item.state == OutboxState::Uncertain
            && item.error_class.as_deref() == Some("local_persist_failed"))
    }

    pub(super) fn outbox_retry_focused(&self, outbox_id: &OutboxId) -> bool {
        matches!(
            &self.restored_focus,
            Some(FocusTarget::OutboxRetryButton(id)) if id == outbox_id
        )
    }

    pub(super) fn handle_retry_outbox_requested(&mut self, outbox_id: OutboxId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let blocked = self
            .snapshot
            .outbox_items
            .iter()
            .find(|item| item.outbox_id == outbox_id)
            .is_some_and(|item| !Self::outbox_retry_allowed(item));
        if blocked {
            self.error_banner = Some(String::from(
                "Delivered, but not saved locally. Use Edit or Discard.",
            ));
            return Task::none();
        }
        let mut was_failed = false;
        {
            let Some(item) = self
                .snapshot
                .outbox_items
                .iter_mut()
                .find(|item| item.outbox_id == outbox_id)
            else {
                return Task::none();
            };
            match item.state {
                OutboxState::Uncertain => {}
                OutboxState::Failed => {
                    item.state = OutboxState::Sending;
                    was_failed = true;
                }
                _ => return Task::none(),
            }
        }
        if was_failed {
            self.spawn_outbox_retry(outbox_id)
        } else {
            self.modal = Some(ConfirmationModal::for_retry_uncertain_outbox(outbox_id));
            Task::none()
        }
    }

    pub(super) fn spawn_outbox_retry(&mut self, outbox_id: OutboxId) -> Task<Message> {
        let core = Arc::clone(&self.core);
        let id = outbox_id.clone();
        Task::perform(
            async move {
                core.retry_outbox_item(&id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::RetryOutboxCompleted(outbox_id, result),
        )
    }

    pub(super) fn handle_retry_outbox_completed(
        &mut self,
        outbox_id: OutboxId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self
            .modal
            .as_ref()
            .is_some_and(|modal| modal.targets_outbox(&outbox_id))
        {
            match result {
                Ok(()) => {
                    self.modal = None;
                    return self.reload_snapshot_task();
                }
                Err(err) => {
                    if let Some(modal) = self.modal.as_mut() {
                        modal.busy = false;
                        if !self.shutting_down {
                            modal.error = Some(err);
                        }
                    }
                    return Task::none();
                }
            }
        }
        match result {
            Ok(()) => self.reload_snapshot_task(),
            Err(err) => {
                self.error_banner = Some(err);
                self.reload_snapshot_task()
            }
        }
    }

    pub(super) fn handle_edit_outbox_requested(&mut self, outbox_id: OutboxId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let core = Arc::clone(&self.core);
        let id = outbox_id.clone();
        Task::perform(
            async move {
                core.edit_outbox_item(&id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::EditOutboxCompleted(outbox_id, result),
        )
    }

    pub(super) fn handle_edit_outbox_completed(
        &mut self,
        _outbox_id: OutboxId,
        result: Result<LocalDraft, String>,
    ) -> Task<Message> {
        match result {
            Ok(draft) => {
                if self.shutting_down {
                    return Task::none();
                }
                let reload = self.reload_snapshot_task();
                if self.surface != ActiveSurface::MailboxList || self.composer.is_some() {
                    return reload;
                }
                let open = self.open_draft_with_return(
                    draft.account_id.clone(),
                    draft.draft_id.clone(),
                    ActiveSurface::MailboxList,
                );
                Task::batch([reload, open])
            }
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(super) fn handle_discard_outbox_requested(&mut self, outbox_id: OutboxId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let core = Arc::clone(&self.core);
        let id = outbox_id.clone();
        Task::perform(
            async move {
                core.discard_outbox_item(&id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::DiscardOutboxCompleted(outbox_id, result),
        )
    }

    pub(super) fn handle_discard_outbox_completed(
        &mut self,
        _outbox_id: OutboxId,
        result: Result<(), String>,
    ) -> Task<Message> {
        match result {
            Ok(()) => self.reload_snapshot_task(),
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }
}
