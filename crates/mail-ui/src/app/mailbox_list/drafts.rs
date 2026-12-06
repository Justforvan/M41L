//! Local Drafts stream handlers: reopen, discard, and keyboard focus for draft rows.

use std::sync::Arc;

use iced::Task;
use iced::widget::operation;
use iced::widget::scrollable::AbsoluteOffset;
use mail_core::domain::{DraftId, DraftKind};

use crate::app::{AppState, Message, format_user_error};

impl AppState {
    pub(in crate::app) fn handle_activate_focused_draft(&mut self) -> Task<Message> {
        let Some(draft_id) = self.mailbox.focused_draft_row.clone() else {
            return Task::none();
        };
        if self.mailbox.focused_draft_discard {
            return self.handle_discard_draft_requested(draft_id);
        }
        self.handle_activate_draft_row(draft_id)
    }

    /// Single Drafts row activation path for pointer and keyboard, resolved from the loaded row.
    pub(in crate::app) fn handle_activate_draft_row(&mut self, draft_id: DraftId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let Some(row) = self
            .mailbox
            .draft_page
            .rows
            .iter()
            .find(|row| row.draft_id == draft_id)
            .cloned()
        else {
            return Task::none();
        };
        match row.draft_kind {
            DraftKind::Composer => self.open_draft(row.account_id, row.draft_id),
            DraftKind::QuickReply => self.handle_open_quick_reply_draft(
                row.account_id,
                row.thread_id,
                row.thread_folder,
                row.draft_id,
            ),
        }
    }

    pub(in crate::app) fn handle_discard_draft_requested(
        &mut self,
        draft_id: DraftId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let core = Arc::clone(&self.core);
        let id = draft_id.clone();
        Task::perform(
            async move {
                core.discard_draft(&id)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |result| Message::DraftDiscarded(draft_id, result),
        )
    }

    pub(in crate::app) fn handle_draft_discarded(
        &mut self,
        draft_id: DraftId,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(()) => {
                self.error_banner = None;
                let mut clamped_page = false;
                if let Some(pos) = self
                    .mailbox
                    .draft_page
                    .rows
                    .iter()
                    .position(|row| row.draft_id == draft_id)
                {
                    self.mailbox.draft_page.rows.remove(pos);
                    self.mailbox.draft_page.total_count =
                        self.mailbox.draft_page.total_count.saturating_sub(1);
                    let clamped = super::MailboxListState::clamp_page_for(
                        self.mailbox.current_page,
                        self.mailbox.draft_page.total_count,
                    );
                    if clamped != self.mailbox.current_page {
                        self.mailbox.current_page = clamped;
                        self.mailbox.scroll_offset_y = 0.0;
                        clamped_page = true;
                    }
                }
                self.mailbox.folder_counts.drafts =
                    self.mailbox.folder_counts.drafts.saturating_sub(1);
                if self.mailbox.focused_draft_row.as_ref() == Some(&draft_id) {
                    self.mailbox.focused_draft_row = None;
                    self.mailbox.focused_draft_discard = false;
                }
                let mut tasks = vec![
                    self.reload_draft_page_task(),
                    self.reload_mailbox_counts_task(),
                ];
                if clamped_page {
                    tasks.push(operation::scroll_to(
                        self.mailbox.scrollable_id.clone(),
                        AbsoluteOffset { x: 0.0, y: 0.0 },
                    ));
                }
                Task::batch(tasks)
            }
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }
}
