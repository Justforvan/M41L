//! `MailboxList` view builders: header chrome, virtualized thread stream, and empty states.

use iced::widget::{
    Svg, button, column, container, row, scrollable, space, stack, svg, text, tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding, Shadow};
use mail_core::domain::{MailboxScope, StandardFolder, SyncConnectivity};

use super::FloatingMenu;
use super::thread_row::{ThreadRowViewState, view_skeleton_rows, view_thread_row};
use crate::app::modal::FocusTarget;
use crate::app::widgets::{
    IconButtonStyle, account_monogram, hairline_rule, icon_tooltip_style, inline_status_strip,
    primary_pill_style, quiet_scrollbar_style, tooltip_icon_button, view_warning_banner,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

impl AppState {
    pub(in crate::app) fn view_mailbox_list(&self) -> Element<'_, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let all_clear = self.is_all_clear_visible();

        let logo_svg = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let logo_btn = tooltip(
            button(logo_svg)
                .padding(tokens::SPACE_1)
                .style(|_theme, status| header_trigger_style(false, status))
                .on_press(Message::LogoScrollToTop),
            text("Scroll to top")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_PRIMARY),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());

        let folder_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::FolderDropdown { .. })
        );
        let folder_focused =
            folder_open || matches!(self.restored_focus, Some(FocusTarget::FolderTrigger));

        let folder_trigger = button(
            row![
                text(self.mailbox.folder.label())
                    .size(tokens::HEADLINE_LG.size)
                    .line_height(tokens::HEADLINE_LG.line_height)
                    .font(tokens::HEADLINE_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(folder_focused, status))
        .on_press(Message::ToggleFolderDropdown);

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

        let account_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::AccountPopover { .. })
        );
        let account_focused =
            account_open || matches!(self.restored_focus, Some(FocusTarget::AccountTrigger));

        let (scope_monogram, scope_word) = match &self.mailbox.scope {
            MailboxScope::AllMailboxes => (String::from("A"), String::from("All")),
            MailboxScope::Account(id) => self
                .snapshot
                .accounts
                .iter()
                .find(|a| &a.account_id == id)
                .map(|a| (account_monogram(&a.display_name), a.display_name.clone()))
                .unwrap_or_else(|| (String::from("A"), String::from("All"))),
        };

        let header_avatar = container(
            text(scope_monogram)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_SEMI_BOLD)
                .color(tokens::ON_PRIMARY),
        )
        .width(tokens::AVATAR_HEADER_SIZE)
        .height(tokens::AVATAR_HEADER_SIZE)
        .center_x(tokens::AVATAR_HEADER_SIZE)
        .center_y(tokens::AVATAR_HEADER_SIZE)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

        let account_trigger = button(
            row![
                header_avatar,
                text(scope_word)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE_SM,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(account_focused, status))
        .on_press(Message::ToggleAccountPopover);

        let mut header = row![
            logo_btn,
            folder_trigger,
            space().width(Fill),
            sync_btn,
            prefs_btn,
            account_trigger,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill);

        // Strictly ONE primary Compose CTA visible at a time: hide top-right pill during All Clear.
        if !all_clear {
            header = header.push(compose_pill_button(icon_btn_size));
        }

        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_4);

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        if let Some(label) = self.offline_banner_label() {
            body = body.push(view_warning_banner(label));
        }

        if let Some(notice) = self.mailbox.compose_notice.as_deref() {
            body = body.push(
                row![
                    inline_status_strip(
                        icons::IconKind::Compose,
                        notice,
                        tokens::PRIMARY_STRONG,
                        tokens::PRIMARY_SOFT,
                    ),
                    space().width(Fill),
                    tooltip_icon_button(
                        icons::IconKind::Close,
                        icons::ICON_SIZE_SM,
                        tokens::AVATAR_HEADER_SIZE,
                        "Dismiss",
                        IconButtonStyle::Normal { active: false },
                        Some(Message::DismissComposeNotice),
                        tooltip::Position::Left,
                    ),
                ]
                .align_y(Alignment::Center)
                .width(Fill),
            );
        }

        let main_area = self.view_mailbox_stream_area(icon_btn_size, is_syncing);
        body = body.push(main_area).width(Fill).height(Fill);

        let base = container(body)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x,
            });

        if let Some(menu) = self.mailbox.floating_menu {
            stack![base, self.view_floating_menu_overlay(menu)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            base.into()
        }
    }

    fn view_mailbox_stream_area(
        &self,
        icon_btn_size: f32,
        is_syncing: bool,
    ) -> Element<'_, Message> {
        if self.is_initial_sync_skeleton_active() {
            return view_skeleton_rows();
        }

        if self.mailbox.page.total_count == 0 {
            if self.mailbox.folder == StandardFolder::Inbox {
                let quiet_sync = tooltip_icon_button(
                    icons::IconKind::Sync,
                    icons::ICON_SIZE,
                    icon_btn_size,
                    "Sync",
                    IconButtonStyle::Normal { active: is_syncing },
                    (!self.shutting_down).then_some(Message::ManualSyncRequested),
                    tooltip::Position::Bottom,
                );
                let actions = row![compose_pill_button(tokens::MIN_TAP_TARGET), quiet_sync]
                    .spacing(tokens::SPACE_3)
                    .align_y(Alignment::Center);

                return container(
                    column![
                        text("All Clear")
                            .size(tokens::DISPLAY_LG.size)
                            .line_height(tokens::DISPLAY_LG.line_height)
                            .font(tokens::DISPLAY_LG.font)
                            .color(tokens::INK_PRIMARY),
                        actions,
                    ]
                    .spacing(tokens::SPACE_6)
                    .align_x(Alignment::Center),
                )
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill)
                .into();
            }

            return container(
                text("Empty")
                    .size(tokens::HEADLINE_MD.size)
                    .line_height(tokens::HEADLINE_MD.line_height)
                    .font(tokens::HEADLINE_MD.font)
                    .color(tokens::INK_MUTED),
            )
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill)
            .into();
        }

        let show_account_tag = self.mailbox.scope == MailboxScope::AllMailboxes;
        let interactions_enabled =
            self.modal.is_none() && self.mailbox.floating_menu.is_none() && !self.shutting_down;
        let triage_btn_size = icon_btn_size.min(tokens::THREAD_ROW_HEIGHT - tokens::SPACE_2);
        let stride = tokens::THREAD_ROW_STRIDE;
        let top_spacer_px = (self.mailbox.page.offset as f32) * stride;
        let rendered_end = self
            .mailbox
            .page
            .offset
            .saturating_add(self.mailbox.page.rows.len() as u64)
            .min(self.mailbox.page.total_count);
        let bottom_spacer_px =
            (self.mailbox.page.total_count.saturating_sub(rendered_end) as f32) * stride;

        let mut list_col = column![].width(Fill);
        if top_spacer_px > 0.0 {
            list_col = list_col.push(space().height(top_spacer_px));
        }

        for row_item in &self.mailbox.page.rows {
            let is_hovered = self.mailbox.hovered_thread.as_ref() == Some(&row_item.thread_id);
            let is_focused = self.mailbox.focused_thread_row.as_ref() == Some(&row_item.thread_id);
            let focused_control = if is_focused {
                self.mailbox.focused_triage_control
            } else {
                None
            };
            list_col = list_col.push(view_thread_row(ThreadRowViewState {
                item: row_item,
                active_folder: self.mailbox.folder,
                show_account_tag,
                show_triage_actions: is_hovered || is_focused,
                row_focused: is_focused,
                focused_control,
                interactions_enabled,
                button_size: triage_btn_size,
            }));
        }

        if bottom_spacer_px > 0.0 {
            list_col = list_col.push(space().height(bottom_spacer_px));
        }

        let padded_list = container(list_col).width(Fill).padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: 0.0,
            right: tokens::SPACE_4,
        });

        scrollable(padded_list)
            .id(self.mailbox.scrollable_id.clone())
            .width(Fill)
            .height(Fill)
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new()
                    .width(6.0)
                    .scroller_width(4.0)
                    .margin(0.0)
                    .spacing(4.0),
            ))
            .style(|_theme, status| quiet_scrollbar_style(status))
            .on_scroll(Message::MailboxScrolled)
            .into()
    }
}

fn compose_pill_button<'a>(height: f32) -> Element<'a, Message> {
    button(
        row![
            icons::icon(icons::IconKind::Compose, icons::ICON_SIZE_SM, tokens::ON_PRIMARY),
            text("Compose")
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::ON_PRIMARY),
        ]
        .height(Fill)
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .height(height)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(|_theme, status| primary_pill_style(status))
    .on_press(Message::ComposeRequested)
    .into()
}

fn header_trigger_style(focused: bool, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };
    let (border_color, border_width) = if focused {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };
    button::Style {
        background,
        text_color: tokens::INK_PRIMARY,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}
