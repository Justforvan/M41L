//! Inbox mailbox-list surface view.

use iced::widget::{Svg, column, container, row, space, svg, text, tooltip};
use iced::{Alignment, Element, Fill, Padding};
use mail_core::domain::SyncConnectivity;

use super::widgets::{IconButtonStyle, account_badge, hairline_rule, tooltip_icon_button};
use super::{AppState, Message};
use crate::theme::{icons, tokens};

impl AppState {
    pub(super) fn view_mailbox_list(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let icon_btn_size = tokens::icon_button_size(self.window_width);

        let mut header = row![
            logo,
            text("Inbox")
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        if let Some(account) = self.active_account() {
            header = header.push(account_badge(account));
        }

        let is_syncing = self
            .sync_statuses
            .values()
            .any(|s| s.connectivity == SyncConnectivity::Syncing);

        let sync_btn = tooltip_icon_button(
            icons::IconKind::Sync,
            icons::ICON_SIZE,
            icon_btn_size,
            "Sync",
            IconButtonStyle::Normal { active: is_syncing },
            (!self.shutting_down).then_some(Message::ManualSyncRequested),
            tooltip::Position::Bottom,
        );

        let prefs_btn = tooltip_icon_button(
            icons::IconKind::Preferences,
            icons::ICON_SIZE,
            icon_btn_size,
            "Preferences",
            IconButtonStyle::Normal { active: false },
            Some(Message::OpenPreferences),
            tooltip::Position::Bottom,
        );

        header = header.push(sync_btn).push(prefs_btn);

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_6);

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        body = body
            .push(space().height(Fill))
            .push(
                container(
                    text("All Clear")
                        .size(tokens::DISPLAY_LG.size)
                        .line_height(tokens::DISPLAY_LG.line_height)
                        .font(tokens::DISPLAY_LG.font)
                        .color(tokens::INK_PRIMARY),
                )
                .center_x(Fill),
            )
            .push(space().height(Fill))
            .width(Fill)
            .height(Fill);

        container(body)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x,
            })
            .into()
    }
}
