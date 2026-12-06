use iced::Task;

use crate::app::{AppState, Message};

use super::*;

impl AppState {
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
}
