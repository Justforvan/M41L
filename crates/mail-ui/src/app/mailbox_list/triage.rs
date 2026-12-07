//! Optimistic thread triage and row hover/keyboard-focus handlers for `MailboxList`.

use std::sync::Arc;

use iced::Task;
use iced::widget::operation;
use iced::widget::scrollable::AbsoluteOffset;
use mail_core::domain::{AccountId, StandardFolder, ThreadId, ThreadTriageAction, TriageOutcome};

use super::RowTriageControl;
use super::triage_controls_for_folder;
use crate::app::focus::{MailboxFocus, SurfaceFocus};
use crate::app::modal::ConfirmationModal;
use crate::app::{ActiveSurface, AppState, Message, format_user_error};
use crate::theme::tokens;

impl AppState {
    pub(in crate::app) fn handle_thread_row_hovered(
        &mut self,
        thread_id: ThreadId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        self.mailbox.hovered_thread = Some(thread_id);
        Task::none()
    }

    pub(in crate::app) fn handle_thread_row_hover_exited(
        &mut self,
        thread_id: ThreadId,
    ) -> Task<Message> {
        if self.mailbox.hovered_thread.as_ref() == Some(&thread_id) {
            self.mailbox.hovered_thread = None;
        }
        Task::none()
    }

    pub(in crate::app) fn handle_mailbox_focus_row_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        self.mailbox.heading_focused = false;
        if self.mailbox.folder == StandardFolder::Drafts {
            if self.mailbox.draft_page.rows.is_empty() {
                return Task::none();
            }
            self.restored_focus = None;
            let len = self.mailbox.draft_page.rows.len();
            let next_idx = match self.mailbox.focused_draft_row.as_ref().and_then(|id| {
                self.mailbox
                    .draft_page
                    .rows
                    .iter()
                    .position(|row| &row.draft_id == id)
            }) {
                Some(cur) => ((cur as isize) + delta).rem_euclid(len as isize) as usize,
                None => {
                    if delta >= 0 {
                        0
                    } else {
                        len - 1
                    }
                }
            };
            self.mailbox.focused_draft_row =
                Some(self.mailbox.draft_page.rows[next_idx].draft_id.clone());
            self.mailbox.focused_draft_discard = false;
            self.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::DraftRow(
                self.mailbox.focused_draft_row.clone().expect("draft row"),
            )));
            return operation::scroll_to(
                self.mailbox.scrollable_id.clone(),
                AbsoluteOffset {
                    x: None,
                    y: Some((next_idx as f32) * tokens::THREAD_ROW_STRIDE),
                },
            );
        }
        if self.mailbox.page.rows.is_empty() {
            return Task::none();
        }
        self.restored_focus = None;
        let len = self.mailbox.page.rows.len();
        let next_idx = match self.mailbox.focused_thread_row.as_ref().and_then(|id| {
            self.mailbox
                .page
                .rows
                .iter()
                .position(|r| &r.thread_id == id)
        }) {
            Some(cur) => ((cur as isize) + delta).rem_euclid(len as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.mailbox.focused_thread_row = Some(self.mailbox.page.rows[next_idx].thread_id.clone());
        self.mailbox.focused_triage_control = None;
        self.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Row(
            self.mailbox
                .focused_thread_row
                .clone()
                .expect("focused row"),
        )));
        operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset {
                x: None,
                y: Some((next_idx as f32) * tokens::THREAD_ROW_STRIDE),
            },
        )
    }

    pub(in crate::app) fn handle_mailbox_focus_triage_move(
        &mut self,
        delta: isize,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        self.mailbox.heading_focused = false;
        if self.mailbox.folder == StandardFolder::Drafts {
            if self.mailbox.focused_draft_row.is_some() {
                self.restored_focus = None;
                self.mailbox.focused_draft_discard = !self.mailbox.focused_draft_discard;
                let draft_id = self
                    .mailbox
                    .focused_draft_row
                    .clone()
                    .expect("focused draft row");
                self.surface_focus = Some(SurfaceFocus::Mailbox(
                    if self.mailbox.focused_draft_discard {
                        MailboxFocus::DraftDiscard(draft_id)
                    } else {
                        MailboxFocus::DraftRow(draft_id)
                    },
                ));
            }
            return Task::none();
        }
        if self.mailbox.focused_thread_row.is_none() {
            return Task::none();
        }
        let controls = triage_controls_for_folder(self.mailbox.folder);
        if controls.is_empty() {
            self.mailbox.focused_triage_control = None;
            let thread_id = self
                .mailbox
                .focused_thread_row
                .clone()
                .expect("focused row");
            self.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Row(thread_id)));
            return Task::none();
        }
        self.restored_focus = None;
        let next_idx = match self
            .mailbox
            .focused_triage_control
            .and_then(|cur| controls.iter().position(|&c| c == cur))
        {
            Some(cur) => ((cur as isize) + delta).rem_euclid(controls.len() as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    controls.len() - 1
                }
            }
        };
        self.mailbox.focused_triage_control = Some(controls[next_idx]);
        let thread_id = self
            .mailbox
            .focused_thread_row
            .clone()
            .expect("focused row");
        self.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::RowTriage(
            thread_id,
            controls[next_idx],
        )));
        Task::none()
    }

    pub(in crate::app) fn handle_mailbox_activate_focused_triage(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        if self.mailbox.folder == StandardFolder::Drafts {
            return self.handle_activate_focused_draft();
        }
        let Some(thread_id) = self.mailbox.focused_thread_row.clone() else {
            return Task::none();
        };
        let Some(row) = self
            .mailbox
            .page
            .rows
            .iter()
            .find(|r| r.thread_id == thread_id)
            .cloned()
        else {
            return Task::none();
        };
        let Some(ctrl) = self.mailbox.focused_triage_control else {
            return self.handle_open_thread(
                row.account_id,
                row.thread_id,
                self.mailbox.folder,
                false,
            );
        };
        match ctrl {
            RowTriageControl::ToggleRead => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::SetRead(row.is_unread),
            ),
            RowTriageControl::ToggleStar => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::SetStarred(!row.is_starred),
            ),
            RowTriageControl::Archive => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::ArchiveThreadInboxOnly,
            ),
            RowTriageControl::MarkNotJunk => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::MarkNotJunk,
            ),
            RowTriageControl::Delete => {
                if self.mailbox.folder == StandardFolder::Trash {
                    self.handle_request_expunge_from_trash(
                        row.account_id,
                        row.thread_id,
                        row.subject,
                    )
                } else {
                    self.handle_thread_triage_requested(
                        row.account_id,
                        row.thread_id,
                        ThreadTriageAction::MoveToTrash,
                    )
                }
            }
        }
    }

    pub(in crate::app) fn handle_mailbox_clear_row_focus(&mut self) -> Task<Message> {
        if self.modal.is_none()
            && self.mailbox.floating_menu.is_none()
            && !self.mailbox.search_query.is_empty()
        {
            return self.handle_clear_search_query();
        }
        self.mailbox.focused_thread_row = None;
        self.mailbox.focused_triage_control = None;
        self.mailbox.focused_draft_row = None;
        self.mailbox.focused_draft_discard = false;
        if matches!(self.surface_focus, Some(SurfaceFocus::Mailbox(_))) {
            self.surface_focus = None;
        }
        self.restored_focus = None;
        Task::none()
    }

    pub(in crate::app) fn handle_request_expunge_from_trash(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        subject: String,
    ) -> Task<Message> {
        let active_folder = match self.surface {
            ActiveSurface::MailboxList => self.mailbox.folder,
            ActiveSurface::MessageView => self.message_view.folder,
            _ => return Task::none(),
        };
        if self.shutting_down
            || self.modal.is_some()
            || self.mailbox.floating_menu.is_some()
            || active_folder != StandardFolder::Trash
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.mailbox.hovered_thread = None;
        self.modal = Some(ConfirmationModal::for_expunge_from_trash(
            account_id, thread_id, subject,
        ));
        Task::none()
    }

    pub(in crate::app) fn handle_thread_triage_requested(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        action: ThreadTriageAction,
    ) -> Task<Message> {
        if self.surface != ActiveSurface::MailboxList
            || self.shutting_down
            || self.modal.is_some()
            || self.mailbox.floating_menu.is_some()
        {
            return Task::none();
        }
        let active_folder = self.mailbox.folder;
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
                .mailbox
                .page
                .rows
                .iter()
                .find(|r| r.thread_id == thread_id)
                .map(|r| r.subject.clone())
                .unwrap_or_default();
            return self.handle_request_expunge_from_trash(account_id, thread_id, subject);
        }

        // Invalidate any in-flight page load so it cannot overwrite the optimistic mutation.
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);

        // Optimistically update the visible slice immediately before async SQLite commit returns.
        let mut clamped_page = false;
        match action {
            ThreadTriageAction::SetRead(read) => {
                let current_unread = self
                    .mailbox
                    .page
                    .rows
                    .iter()
                    .find(|r| r.thread_id == thread_id)
                    .map(|r| r.is_unread);
                if let Some(was_unread) = current_unread
                    && was_unread == read
                {
                    if read && self.mailbox.unread_only {
                        clamped_page = self.remove_optimistic_row(&thread_id);
                    } else {
                        if let Some(row) = self
                            .mailbox
                            .page
                            .rows
                            .iter_mut()
                            .find(|r| r.thread_id == thread_id)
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
            ThreadTriageAction::SetStarred(starred) => {
                if !starred && self.mailbox.starred_only {
                    clamped_page = self.remove_optimistic_row(&thread_id);
                } else if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter_mut()
                    .find(|r| r.thread_id == thread_id)
                {
                    row.is_starred = starred;
                }
            }
            ThreadTriageAction::ArchiveThreadInboxOnly
            | ThreadTriageAction::MoveToTrash
            | ThreadTriageAction::MarkNotJunk => {
                clamped_page = self.remove_optimistic_row(&thread_id);
            }
            ThreadTriageAction::ExpungeFromTrash => unreachable!(),
        }

        self.mailbox.in_flight_triage = self.mailbox.in_flight_triage.saturating_add(1);
        let core = Arc::clone(&self.core);
        let triage_task = Task::perform(
            async move {
                core.triage_thread(&account_id, &thread_id, active_folder, action)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            Message::ThreadTriageCompleted,
        );
        if clamped_page {
            Task::batch([
                operation::scroll_to(
                    self.mailbox.scrollable_id.clone(),
                    AbsoluteOffset { x: 0.0, y: 0.0 },
                ),
                triage_task,
            ])
        } else {
            triage_task
        }
    }

    pub(in crate::app) fn handle_thread_triage_completed(
        &mut self,
        result: Result<TriageOutcome, String>,
    ) -> Task<Message> {
        self.mailbox.in_flight_triage = self.mailbox.in_flight_triage.saturating_sub(1);
        if self.shutting_down {
            return Task::none();
        }
        let is_err = result.is_err();
        if let Err(err) = result {
            self.error_banner = Some(err);
        }
        if self.mailbox.in_flight_triage == 0 || is_err {
            self.reload_mailbox_data_task()
        } else {
            Task::none()
        }
    }

    pub(in crate::app) fn remove_optimistic_row(&mut self, thread_id: &ThreadId) -> bool {
        let mut clamped_page = false;
        if let Some(pos) = self
            .mailbox
            .page
            .rows
            .iter()
            .position(|r| &r.thread_id == thread_id)
        {
            let removed = self.mailbox.page.rows.remove(pos);
            self.mailbox.page.total_count = self.mailbox.page.total_count.saturating_sub(1);
            if removed.is_unread {
                self.mailbox.page.unread_count = self.mailbox.page.unread_count.saturating_sub(1);
            }
            let clamped = super::MailboxListState::clamp_page_for(
                self.mailbox.current_page,
                self.mailbox.page.total_count,
            );
            if clamped != self.mailbox.current_page {
                self.mailbox.current_page = clamped;
                self.mailbox.scroll_offset_y = 0.0;
                clamped_page = true;
            }
        }
        if self.mailbox.hovered_thread.as_ref() == Some(thread_id) {
            self.mailbox.hovered_thread = None;
        }
        if self.mailbox.focused_thread_row.as_ref() == Some(thread_id) {
            self.mailbox.focused_thread_row = None;
            self.mailbox.focused_triage_control = None;
        }
        if matches!(
            &self.surface_focus,
            Some(SurfaceFocus::Mailbox(
                MailboxFocus::Row(id) | MailboxFocus::RowTriage(id, _)
            )) if id == thread_id
        ) {
            self.surface_focus = None;
        }
        clamped_page
    }
}
