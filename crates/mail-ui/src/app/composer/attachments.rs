use std::path::PathBuf;
use std::sync::Arc;

use iced::Task;
use mail_core::domain::AttachmentId;

use crate::app::{AppState, Message, format_user_error};

use super::*;

impl AppState {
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
}
