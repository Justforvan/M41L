//! Top-level surface dispatch and modal overlay composition for `AppState`.

use iced::widget::{container, stack};
use iced::{Background, Element, Fill};

use super::{ActiveSurface, AppState, Message};
use crate::app::widgets;
use crate::theme::tokens;

impl AppState {
    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
            ActiveSurface::MessageView => self.view_message_view(),
            ActiveSurface::Composer => self.view_composer(),
            ActiveSurface::Preferences => self.view_preferences(),
        };

        let base = container(content)
            .width(Fill)
            .height(Fill)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::CANVAS)),
                text_color: Some(tokens::INK_PRIMARY),
                ..container::Style::default()
            });

        if let Some(modal) = &self.modal {
            stack![base, self.view_modal_overlay(modal)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            base.into()
        }
    }

    pub(super) fn view_error_banner(&self) -> Option<Element<'_, Message>> {
        self.error_banner.as_deref().map(widgets::view_error_banner)
    }
}
