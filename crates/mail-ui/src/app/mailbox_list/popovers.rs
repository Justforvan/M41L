//! Layer 3 floating Folder Dropdown and Account Avatar Popover overlays (`0px` layout shift).

use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::{button, column, container, mouse_area, opaque, row, scrollable, space, text};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding, Shadow, window};
use mail_core::domain::{AccountSummary, MailboxScope, StandardFolder};

use super::super::widgets::{
    account_monogram, hairline_rule, quiet_scrollbar_style, quiet_vertical_scrollbar,
};
use super::super::{AppState, Message};
use super::folder_icon;
use crate::theme::{icons, tokens};

/// Active Layer 3 floating menu overlay (`0px` layout shift, mutually exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatingMenu {
    FolderDropdown { highlighted: usize },
    AccountPopover { highlighted: usize },
}

impl FloatingMenu {
    pub const fn highlighted(self) -> usize {
        match self {
            Self::FolderDropdown { highlighted } | Self::AccountPopover { highlighted } => {
                highlighted
            }
        }
    }

    pub fn set_highlighted(&mut self, index: usize) {
        match self {
            Self::FolderDropdown { highlighted } | Self::AccountPopover { highlighted } => {
                *highlighted = index;
            }
        }
    }
}

/// Maps keyboard events while a Layer 3 `FloatingMenu` is open (`ArrowDown`/`ArrowUp`/`Enter`/`Space`/`Esc`).
pub(crate) fn map_floating_menu_event(
    event: Event,
    _status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        return None;
    };
    let no_cmd_mods = !modifiers.control() && !modifiers.alt() && !modifiers.logo();
    if !no_cmd_mods {
        return None;
    }

    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::Escape) if !repeat => {
            Some(Message::CloseFloatingMenu)
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
            Some(Message::FloatingMenuMove(1))
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowUp) => Some(Message::FloatingMenuMove(-1)),
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
            if !repeat =>
        {
            Some(Message::FloatingMenuActivate)
        }
        keyboard::Key::Character(" ") if !repeat => Some(Message::FloatingMenuActivate),
        _ => None,
    }
}

impl AppState {
    pub(super) fn view_floating_menu_overlay<'a>(
        &'a self,
        menu: FloatingMenu,
    ) -> Element<'a, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let top_offset = tokens::CANVAS_GUTTER_TOP + 52.0;
        let max_inner_width = (self.window_width - gutter_x * 2.0).max(200.0);

        let positioned = match menu {
            FloatingMenu::FolderDropdown { highlighted } => {
                let width = tokens::POPOVER_FOLDER_WIDTH.min(max_inner_width);
                let popover = opaque(self.view_folder_dropdown(highlighted, width));
                container(popover)
                    .width(Fill)
                    .height(Fill)
                    .padding(Padding {
                        top: top_offset,
                        left: gutter_x,
                        right: gutter_x,
                        bottom: tokens::SPACE_4,
                    })
                    .align_x(Alignment::Start)
                    .align_y(Alignment::Start)
            }
            FloatingMenu::AccountPopover { highlighted } => {
                let width = tokens::POPOVER_ACCOUNT_WIDTH.min(max_inner_width);
                let max_height = (self.mailbox.viewport_height - top_offset - tokens::SPACE_6)
                    .max(160.0);
                let popover = opaque(self.view_account_popover(highlighted, width, max_height));
                container(popover)
                    .width(Fill)
                    .height(Fill)
                    .padding(Padding {
                        top: top_offset,
                        left: gutter_x,
                        right: gutter_x,
                        bottom: tokens::SPACE_4,
                    })
                    .align_x(Alignment::End)
                    .align_y(Alignment::Start)
            }
        };

        mouse_area(positioned)
            .on_press(Message::CloseFloatingMenu)
            .into()
    }

    fn view_folder_dropdown<'a>(&'a self, highlighted: usize, width: f32) -> Element<'a, Message> {
        let mut col = column![].spacing(tokens::SPACE_1).width(Fill);

        for (idx, folder) in StandardFolder::PRIMARY_FOLDERS.iter().copied().enumerate() {
            col = col.push(self.view_folder_dropdown_item(folder, idx == highlighted));
        }

        col = col.push(
            container(hairline_rule()).padding(Padding {
                top: tokens::SPACE_1,
                bottom: tokens::SPACE_1,
                left: 0.0,
                right: 0.0,
            }),
        );

        let disposal_base = StandardFolder::PRIMARY_FOLDERS.len();
        for (offset, folder) in StandardFolder::DISPOSAL_FOLDERS.iter().copied().enumerate() {
            col = col.push(
                self.view_folder_dropdown_item(folder, disposal_base + offset == highlighted),
            );
        }

        popover_shell(col.into(), width)
    }

    fn view_folder_dropdown_item<'a>(
        &'a self,
        folder: StandardFolder,
        highlighted: bool,
    ) -> Element<'a, Message> {
        let active = self.mailbox.folder == folder;
        let count = self.mailbox.folder_counts.count_for(folder);
        let fg = if active {
            tokens::PRIMARY_STRONG
        } else {
            tokens::INK_PRIMARY
        };

        let mut content = row![
            icons::icon(folder_icon(folder), icons::ICON_SIZE_SM, fg),
            text(folder.label())
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(if active {
                    tokens::FONT_SANS_SEMI_BOLD
                } else {
                    tokens::LABEL_LG.font
                })
                .color(fg),
            space().width(Fill),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        if count > 0 {
            content = content.push(
                text(count.to_string())
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font)
                    .color(if active {
                        tokens::PRIMARY_STRONG
                    } else {
                        tokens::INK_MUTED
                    }),
            );
        }

        if active {
            content = content.push(icons::icon(
                icons::IconKind::Check,
                icons::ICON_SIZE_SM,
                tokens::PRIMARY_STRONG,
            ));
        }

        button(content)
            .width(Fill)
            .height(tokens::tap_height(self.window_width))
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(move |_theme, status| popover_item_style(active, highlighted, status))
            .on_press(Message::SelectFolder(folder))
            .into()
    }

    fn view_account_popover<'a>(
        &'a self,
        highlighted: usize,
        width: f32,
        max_height: f32,
    ) -> Element<'a, Message> {
        let mut col = column![].spacing(tokens::SPACE_1).width(Fill);

        // Item 0: All Mailboxes
        let all_active = self.mailbox.scope == MailboxScope::AllMailboxes;
        let total_unread: u64 = self.mailbox.account_unread_counts.values().copied().sum();
        col = col.push(view_all_accounts_item(
            all_active,
            highlighted == 0,
            total_unread,
            self.window_width,
        ));

        // Items 1..=N: Individual accounts
        for (idx, account) in self.snapshot.accounts.iter().enumerate() {
            let item_index = idx + 1;
            let active = matches!(
                &self.mailbox.scope,
                MailboxScope::Account(id) if id == &account.account_id
            );
            let unread = self
                .mailbox
                .account_unread_counts
                .get(&account.account_id)
                .copied()
                .unwrap_or(0);
            col = col.push(view_account_popover_item(
                account,
                active,
                item_index == highlighted,
                unread,
            ));
        }

        // Hairline separator + Add Account
        col = col.push(
            container(hairline_rule()).padding(Padding {
                top: tokens::SPACE_1,
                bottom: tokens::SPACE_1,
                left: 0.0,
                right: 0.0,
            }),
        );

        let add_idx = self.snapshot.accounts.len() + 1;
        let add_highlighted = highlighted == add_idx;
        let add_row = row![
            icons::icon(icons::IconKind::Add, icons::ICON_SIZE_SM, tokens::INK_PRIMARY),
            text("Add")
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::INK_PRIMARY),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        col = col.push(
            button(add_row)
                .width(Fill)
                .height(tokens::tap_height(self.window_width))
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(move |_theme, status| popover_item_style(false, add_highlighted, status))
                .on_press(Message::AccountPopoverAddAccount),
        );

        let bounded = container(
            scrollable(col)
                .height(Length::Shrink)
                .direction(quiet_vertical_scrollbar())
                .style(|_theme, status| quiet_scrollbar_style(status)),
        )
        .width(Fill)
        .max_height(max_height);

        popover_shell(bounded.into(), width)
    }
}

fn view_all_accounts_item<'a>(
    active: bool,
    highlighted: bool,
    total_unread: u64,
    window_width: f32,
) -> Element<'a, Message> {
    let fg = if active {
        tokens::PRIMARY_STRONG
    } else {
        tokens::INK_PRIMARY
    };
    let avatar = mini_avatar("A", active);

    let mut content = row![
        avatar,
        text("All")
            .size(tokens::LABEL_LG.size)
            .line_height(tokens::LABEL_LG.line_height)
            .font(if active {
                tokens::FONT_SANS_SEMI_BOLD
            } else {
                tokens::LABEL_LG.font
            })
            .color(fg),
        space().width(Fill),
    ]
    .spacing(tokens::SPACE_3)
    .align_y(Alignment::Center)
    .width(Fill);

    if total_unread > 0 {
        content = content.push(
            text(total_unread.to_string())
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(if active {
                    tokens::PRIMARY_STRONG
                } else {
                    tokens::INK_MUTED
                }),
        );
    }

    if active {
        content = content.push(icons::icon(
            icons::IconKind::Check,
            icons::ICON_SIZE_SM,
            tokens::PRIMARY_STRONG,
        ));
    }

    button(content)
        .width(Fill)
        .height(tokens::tap_height(window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(move |_theme, status| popover_item_style(active, highlighted, status))
        .on_press(Message::SelectMailboxScope(MailboxScope::AllMailboxes))
        .into()
}

fn view_account_popover_item<'a>(
    account: &'a AccountSummary,
    active: bool,
    highlighted: bool,
    unread_count: u64,
) -> Element<'a, Message> {
    let fg = if active {
        tokens::PRIMARY_STRONG
    } else {
        tokens::INK_PRIMARY
    };
    let monogram = account_monogram(&account.display_name);
    let avatar = mini_avatar(&monogram, active);

    let default_email = account
        .sender_identities
        .iter()
        .find(|id| id.is_default)
        .or_else(|| account.sender_identities.first())
        .map(|id| id.email_address.as_str())
        .unwrap_or(account.imap_username.as_str());

    let labels = column![
        text(account.display_name.as_str())
            .size(tokens::LABEL_LG.size)
            .line_height(tokens::LABEL_LG.line_height)
            .font(if active {
                tokens::FONT_SANS_SEMI_BOLD
            } else {
                tokens::LABEL_LG.font
            })
            .color(fg)
            .wrapping(text::Wrapping::Word),
        text(default_email)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_MUTED)
            .wrapping(text::Wrapping::Word),
    ]
    .spacing(2.0)
    .width(Fill);

    let mut content = row![avatar, labels, space().width(Fill)]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

    if unread_count > 0 {
        content = content.push(
            text(unread_count.to_string())
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(if active {
                    tokens::PRIMARY_STRONG
                } else {
                    tokens::INK_MUTED
                }),
        );
    }

    if active {
        content = content.push(icons::icon(
            icons::IconKind::Check,
            icons::ICON_SIZE_SM,
            tokens::PRIMARY_STRONG,
        ));
    }

    button(content)
        .width(Fill)
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(move |_theme, status| popover_item_style(active, highlighted, status))
        .on_press(Message::SelectMailboxScope(MailboxScope::Account(
            account.account_id.clone(),
        )))
        .into()
}

fn mini_avatar<'a>(letter: &str, active: bool) -> Element<'a, Message> {
    let bg = if active {
        tokens::PRIMARY
    } else {
        tokens::SURFACE_WELL
    };
    let fg = if active {
        tokens::ON_PRIMARY
    } else {
        tokens::INK_SECONDARY
    };
    container(
        text(letter.to_owned())
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::FONT_SANS_SEMI_BOLD)
            .color(fg),
    )
    .width(tokens::AVATAR_HEADER_SIZE)
    .height(tokens::AVATAR_HEADER_SIZE)
    .center_x(tokens::AVATAR_HEADER_SIZE)
    .center_y(tokens::AVATAR_HEADER_SIZE)
    .style(move |_theme| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_FULL.into(),
        },
        ..container::Style::default()
    })
    .into()
}

fn popover_shell<'a>(content: Element<'a, Message>, width: f32) -> Element<'a, Message> {
    container(content)
        .width(width)
        .padding(tokens::SPACE_2)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_PURE)),
            text_color: Some(tokens::INK_PRIMARY),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::ROUNDED_POPOVER.into(),
            },
            shadow: tokens::LAYER_3_SHADOW,
            snap: true,
        })
        .into()
}

fn popover_item_style(active: bool, highlighted: bool, status: button::Status) -> button::Style {
    let background = if active {
        Some(Background::Color(tokens::PRIMARY_SOFT))
    } else if highlighted || matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(Background::Color(tokens::SURFACE_WELL))
    } else {
        None
    };

    let (border_color, border_width) = if highlighted {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background,
        text_color: if active {
            tokens::PRIMARY_STRONG
        } else {
            tokens::INK_PRIMARY
        },
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}
