use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::operation;
use iced::{Task, window};

use crate::app::{AppState, Message};

use super::*;

impl AppState {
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
