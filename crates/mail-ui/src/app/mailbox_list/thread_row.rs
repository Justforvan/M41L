//! Flat 2-line hairline-divided Thread Row with sibling hover/focus triage controls and static skeletons.

use iced::mouse;
use iced::widget::{column, container, mouse_area, row, space, text, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding};
use mail_core::domain::{DraftSummary, StandardFolder, ThreadListRow, ThreadTriageAction};

use super::super::Message;
use super::super::widgets::{
    IconButtonStyle, account_monogram, hairline_rule, tooltip_icon_button,
};
use crate::theme::{icons, tokens};

const SKELETON_ROW_COUNT: usize = 6;

/// Sibling icon-only triage button slots on a `ThreadRow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowTriageControl {
    ToggleRead,
    ToggleStar,
    Archive,
    MarkNotJunk,
    Delete,
}

/// Returns the folder-appropriate triage controls for a `ThreadRow` (zero dead buttons).
pub const fn triage_controls_for_folder(folder: StandardFolder) -> &'static [RowTriageControl] {
    match folder {
        StandardFolder::Inbox => &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Archive,
            RowTriageControl::Delete,
        ],
        StandardFolder::Junk => &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::MarkNotJunk,
            RowTriageControl::Delete,
        ],
        StandardFolder::Sent | StandardFolder::Archive | StandardFolder::Trash => &[
            RowTriageControl::ToggleRead,
            RowTriageControl::ToggleStar,
            RowTriageControl::Delete,
        ],
        StandardFolder::Drafts => &[],
    }
}

/// View parameters for rendering one `ThreadRow`.
pub(super) struct ThreadRowViewState<'a> {
    pub item: &'a ThreadListRow,
    pub active_folder: StandardFolder,
    pub show_account_tag: bool,
    pub show_triage_actions: bool,
    pub row_focused: bool,
    pub focused_control: Option<RowTriageControl>,
    pub interactions_enabled: bool,
    pub button_size: f32,
    pub window_width: f32,
}

/// Left/right column split for the row band. The widened `3:2` lane holds four `44px` controls
/// at compact widths and four `38px` controls through `NARROW_TRIAGE_MAX`.
pub(crate) fn row_column_split(window_width: f32) -> (u16, u16) {
    if window_width.is_finite() && window_width <= tokens::NARROW_TRIAGE_MAX {
        (3, 2)
    } else {
        (3, 1)
    }
}

/// Formats a compact, human-readable timestamp from an ISO-8601 `received_at` string.
pub(crate) fn format_row_timestamp(iso_str: &str) -> String {
    let trimmed = iso_str.trim();
    if trimmed.is_ascii() && trimmed.len() >= 16 && trimmed.as_bytes().get(10) == Some(&b'T') {
        let month = &trimmed[5..7];
        let day = trimmed[8..10].trim_start_matches('0');
        let month_name = match month {
            "01" => "Jan",
            "02" => "Feb",
            "03" => "Mar",
            "04" => "Apr",
            "05" => "May",
            "06" => "Jun",
            "07" => "Jul",
            "08" => "Aug",
            "09" => "Sep",
            "10" => "Oct",
            "11" => "Nov",
            "12" => "Dec",
            _ => month,
        };
        let day_str = if day.is_empty() { "0" } else { day };
        return format!("{month_name} {day_str}");
    }
    trimmed.to_owned()
}

/// Renders one flat 2-line hairline-divided Thread Row (`THREAD_ROW_HEIGHT` + `1px` hairline)
/// with sibling (non-nested) flush-right triage buttons on pointer hover or keyboard focus.
pub(super) fn view_thread_row<'a>(state: ThreadRowViewState<'a>) -> Element<'a, Message> {
    let item = state.item;
    let controls = triage_controls_for_folder(state.active_folder);
    let reveal_triage =
        state.show_triage_actions && state.interactions_enabled && !controls.is_empty();

    let sender_label = if item.sender_name.trim().is_empty() {
        if item.sender_address.trim().is_empty() {
            "Unknown sender"
        } else {
            item.sender_address.as_str()
        }
    } else {
        item.sender_name.as_str()
    };

    let unread_dot = container(space())
        .width(tokens::UNREAD_DOT_SIZE)
        .height(tokens::UNREAD_DOT_SIZE)
        .style(move |_theme| container::Style {
            background: if item.is_unread {
                Some(Background::Color(tokens::PRIMARY))
            } else {
                None
            },
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

    let initials = account_monogram(sender_label);
    let avatar = container(
        text(initials)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::FONT_SANS_SEMI_BOLD)
            .color(tokens::INK_SECONDARY),
    )
    .width(tokens::AVATAR_ROW_SIZE)
    .height(tokens::AVATAR_ROW_SIZE)
    .center_x(tokens::AVATAR_ROW_SIZE)
    .center_y(tokens::AVATAR_ROW_SIZE)
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::SURFACE_WELL)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_FULL.into(),
        },
        ..container::Style::default()
    });

    let sender_font = if item.is_unread {
        tokens::FONT_SANS_SEMI_BOLD
    } else {
        tokens::FONT_SANS_REGULAR
    };

    let mut line_1 = row![
        text(sender_label)
            .size(tokens::BODY_MD.size)
            .line_height(tokens::BODY_MD.line_height)
            .font(sender_font)
            .color(tokens::INK_PRIMARY)
            .wrapping(text::Wrapping::None),
    ]
    .spacing(tokens::SPACE_2)
    .align_y(Alignment::Center)
    .width(Fill);

    if item.message_count > 1 {
        line_1 = line_1.push(
            text(item.message_count.to_string())
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED),
        );
    }

    if state.show_account_tag && !item.account_display_name.trim().is_empty() {
        let tag = container(
            text(item.account_display_name.as_str())
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_SECONDARY),
        )
        .padding(Padding {
            top: 2.0,
            bottom: 2.0,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::ROUNDED_XS.into(),
            },
            ..container::Style::default()
        });
        line_1 = line_1.push(tag);
    }

    let subject_text = if item.subject.trim().is_empty() {
        "(No subject)"
    } else {
        item.subject.as_str()
    };
    let snippet_trimmed = item.snippet.trim();
    let line_2_content = if snippet_trimmed.is_empty() {
        subject_text.to_owned()
    } else {
        format!("{subject_text} · {snippet_trimmed}")
    };

    let line_2 = text(line_2_content)
        .size(tokens::BODY_SM.size)
        .line_height(tokens::BODY_SM.line_height)
        .font(if item.is_unread {
            tokens::FONT_SANS_MEDIUM
        } else {
            tokens::FONT_SANS_REGULAR
        })
        .color(if item.is_unread {
            tokens::INK_SECONDARY
        } else {
            tokens::INK_MUTED
        })
        .width(Fill)
        .wrapping(text::Wrapping::None);

    let text_col = container(column![line_1, line_2].spacing(tokens::SPACE_1).width(Fill))
        .width(Fill)
        .clip(true);

    let right_sibling: Element<'a, Message> = if reveal_triage {
        // Each tooltip_icon_button reserves 2px focus_ring padding on every side, giving 4px
        // between adjacent buttons without widening the strip past the narrow/3:1 lane budget.
        let mut strip = row![].spacing(0.0).align_y(Alignment::Center);
        for &ctrl in controls {
            let focused = state.focused_control == Some(ctrl);
            strip = strip.push(build_triage_button(
                item,
                state.active_folder,
                ctrl,
                focused,
                state.button_size,
            ));
        }
        container(strip)
            .padding(Padding {
                top: 0.0,
                bottom: 0.0,
                left: tokens::FOCUS_RING_OFFSET,
                right: tokens::FOCUS_RING_OFFSET,
            })
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::SURFACE_WELL)),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: tokens::RADIUS_SM.into(),
                },
                ..container::Style::default()
            })
            .into()
    } else {
        let mut passive = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        if item.is_starred {
            passive = passive.push(icons::icon(
                icons::IconKind::Star,
                icons::ICON_SIZE_SM,
                tokens::WARNING,
            ));
        }
        if item.has_attachments {
            passive = passive.push(icons::icon(
                icons::IconKind::Attach,
                icons::ICON_SIZE_SM,
                tokens::INK_MUTED,
            ));
        }
        passive = passive.push(
            text(format_row_timestamp(&item.latest_message_at))
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED),
        );
        passive.into()
    };

    let row_highlight = reveal_triage || (state.row_focused && state.interactions_enabled);
    let show_row_focus_ring =
        state.row_focused && state.focused_control.is_none() && state.interactions_enabled;

    // 3/4 left content + 1/4 right icons/timestamp so long snippets never overlap triage actions.
    let left_content = container(
        row![unread_dot, avatar, text_col]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill),
    )
    .width(Fill)
    .clip(true);

    let (left_portion, right_portion) = row_column_split(state.window_width);

    let left_region: Element<'a, Message> = if state.interactions_enabled {
        container(
            mouse_area(left_content)
                .on_press(Message::OpenThread {
                    account_id: item.account_id.clone(),
                    thread_id: item.thread_id.clone(),
                })
                .interaction(mouse::Interaction::Pointer),
        )
        .width(Length::FillPortion(left_portion))
        .into()
    } else {
        container(left_content)
            .width(Length::FillPortion(left_portion))
            .into()
    };

    let right_inner: Element<'a, Message> = if state.interactions_enabled && !reveal_triage {
        mouse_area(right_sibling)
            .on_press(Message::OpenThread {
                account_id: item.account_id.clone(),
                thread_id: item.thread_id.clone(),
            })
            .interaction(mouse::Interaction::Pointer)
            .into()
    } else {
        right_sibling
    };

    let right_region = container(right_inner)
        .width(Length::FillPortion(right_portion))
        .align_x(iced::alignment::Horizontal::Right);

    let band = container(
        row![left_region, right_region]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill),
    )
    .width(Fill)
    .height(tokens::THREAD_ROW_HEIGHT)
    .center_y(tokens::THREAD_ROW_HEIGHT)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_1,
        right: tokens::SPACE_1,
    })
    .style(move |_theme| container::Style {
        background: row_highlight.then_some(Background::Color(tokens::SURFACE_WELL)),
        border: Border {
            color: if show_row_focus_ring {
                tokens::PRIMARY
            } else {
                Color::TRANSPARENT
            },
            width: if show_row_focus_ring {
                tokens::FOCUS_RING_WIDTH
            } else {
                0.0
            },
            radius: tokens::RADIUS_SM.into(),
        },
        ..container::Style::default()
    });

    let interactive_band: Element<'a, Message> = if state.interactions_enabled {
        mouse_area(band)
            .on_enter(Message::ThreadRowHovered(item.thread_id.clone()))
            .on_exit(Message::ThreadRowHoverExited(item.thread_id.clone()))
            .into()
    } else {
        band.into()
    };

    column![interactive_band, hairline_rule()]
        .width(Fill)
        .into()
}

/// View parameters for rendering one local Drafts row.
pub(super) struct DraftRowViewState<'a> {
    pub item: &'a DraftSummary,
    pub show_account_tag: bool,
    pub row_focused: bool,
    pub discard_focused: bool,
    pub interactions_enabled: bool,
    pub button_size: f32,
}

/// Renders one local Draft row with subject, recipients, timestamp, reopen, and discard.
pub(super) fn view_draft_row<'a>(state: DraftRowViewState<'a>) -> Element<'a, Message> {
    let item = state.item;
    let subject = if item.subject.trim().is_empty() {
        "(No subject)"
    } else {
        item.subject.as_str()
    };

    let mut line_1 = row![
        text(subject)
            .size(tokens::BODY_MD.size)
            .line_height(tokens::BODY_MD.line_height)
            .font(tokens::FONT_SANS_SEMI_BOLD)
            .color(tokens::INK_PRIMARY)
            .wrapping(text::Wrapping::None),
    ]
    .spacing(tokens::SPACE_2)
    .align_y(Alignment::Center)
    .width(Fill);

    if state.show_account_tag && !item.account_display_name.trim().is_empty() {
        let tag = container(
            text(item.account_display_name.as_str())
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_SECONDARY),
        )
        .padding(Padding {
            top: 2.0,
            bottom: 2.0,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::ROUNDED_XS.into(),
            },
            ..container::Style::default()
        });
        line_1 = line_1.push(tag);
    }

    let recipients = if item.to_addrs.is_empty() {
        String::from("(No recipients)")
    } else {
        item.to_addrs.join(", ")
    };
    let mut line_2 = row![
        text(recipients)
            .size(tokens::BODY_SM.size)
            .line_height(tokens::BODY_SM.line_height)
            .font(tokens::BODY_SM.font)
            .color(tokens::INK_MUTED)
            .width(Fill)
            .wrapping(text::Wrapping::None),
    ]
    .spacing(tokens::SPACE_2)
    .align_y(Alignment::Center)
    .width(Fill);
    if item.has_attachments {
        line_2 = line_2.push(icons::icon(
            icons::IconKind::Attach,
            icons::ICON_SIZE_SM,
            tokens::INK_MUTED,
        ));
    }
    line_2 = line_2.push(
        text(format_row_timestamp(&item.updated_at))
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_MUTED),
    );

    let text_col = container(column![line_1, line_2].spacing(tokens::SPACE_1).width(Fill))
        .width(Fill)
        .clip(true);

    let discard_btn = tooltip_icon_button(
        icons::IconKind::Discard,
        icons::ICON_SIZE_SM,
        state.button_size,
        "Discard draft",
        IconButtonStyle::Danger {
            focused: state.discard_focused,
        },
        state
            .interactions_enabled
            .then(|| Message::DiscardDraftRequested(item.draft_id.clone())),
        tooltip::Position::Top,
    );

    let title_area: Element<'a, Message> = if state.interactions_enabled {
        mouse_area(
            container(text_col)
                .height(Fill)
                .center_y(tokens::THREAD_ROW_HEIGHT),
        )
        .on_press(Message::ActivateDraft(item.draft_id.clone()))
        .interaction(mouse::Interaction::Pointer)
        .into()
    } else {
        text_col.into()
    };

    let show_row_focus_ring = state.row_focused && !state.discard_focused;
    let band = container(
        row![title_area, discard_btn]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill),
    )
    .width(Fill)
    .height(tokens::THREAD_ROW_HEIGHT)
    .center_y(tokens::THREAD_ROW_HEIGHT)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_1,
        right: tokens::SPACE_1,
    })
    .style(move |_theme| container::Style {
        background: state
            .row_focused
            .then_some(Background::Color(tokens::SURFACE_WELL)),
        border: Border {
            color: if show_row_focus_ring {
                tokens::PRIMARY
            } else {
                Color::TRANSPARENT
            },
            width: if show_row_focus_ring {
                tokens::FOCUS_RING_WIDTH
            } else {
                0.0
            },
            radius: tokens::RADIUS_SM.into(),
        },
        ..container::Style::default()
    });

    column![band, hairline_rule()].width(Fill).into()
}

fn build_triage_button<'a>(
    item: &'a ThreadListRow,
    active_folder: StandardFolder,
    control: RowTriageControl,
    focused: bool,
    button_size: f32,
) -> Element<'a, Message> {
    match control {
        RowTriageControl::ToggleRead => {
            let label = if item.is_unread {
                "Mark read"
            } else {
                "Mark unread"
            };
            tooltip_icon_button(
                icons::IconKind::MarkRead,
                icons::ICON_SIZE_SM,
                button_size,
                label,
                IconButtonStyle::Triage {
                    active: false,
                    focused,
                    warning_tint: false,
                },
                Some(Message::ThreadTriageRequested(
                    item.account_id.clone(),
                    item.thread_id.clone(),
                    ThreadTriageAction::SetRead(item.is_unread),
                )),
                tooltip::Position::Top,
            )
        }
        RowTriageControl::ToggleStar => {
            let label = if item.is_starred {
                "Remove star"
            } else {
                "Star"
            };
            tooltip_icon_button(
                icons::IconKind::Star,
                icons::ICON_SIZE_SM,
                button_size,
                label,
                IconButtonStyle::Triage {
                    active: item.is_starred,
                    focused,
                    warning_tint: true,
                },
                Some(Message::ThreadTriageRequested(
                    item.account_id.clone(),
                    item.thread_id.clone(),
                    ThreadTriageAction::SetStarred(!item.is_starred),
                )),
                tooltip::Position::Top,
            )
        }
        RowTriageControl::Archive => tooltip_icon_button(
            icons::IconKind::Archive,
            icons::ICON_SIZE_SM,
            button_size,
            "Archive",
            IconButtonStyle::Triage {
                active: false,
                focused,
                warning_tint: false,
            },
            Some(Message::ThreadTriageRequested(
                item.account_id.clone(),
                item.thread_id.clone(),
                ThreadTriageAction::ArchiveThreadInboxOnly,
            )),
            tooltip::Position::Top,
        ),
        RowTriageControl::MarkNotJunk => tooltip_icon_button(
            icons::IconKind::NotJunk,
            icons::ICON_SIZE_SM,
            button_size,
            "Not Junk",
            IconButtonStyle::Triage {
                active: false,
                focused,
                warning_tint: false,
            },
            Some(Message::ThreadTriageRequested(
                item.account_id.clone(),
                item.thread_id.clone(),
                ThreadTriageAction::MarkNotJunk,
            )),
            tooltip::Position::Top,
        ),
        RowTriageControl::Delete => {
            let (label, msg) = if active_folder == StandardFolder::Trash {
                (
                    "Delete permanently",
                    Message::RequestExpungeFromTrash {
                        account_id: item.account_id.clone(),
                        thread_id: item.thread_id.clone(),
                        subject: item.subject.clone(),
                    },
                )
            } else {
                (
                    "Delete",
                    Message::ThreadTriageRequested(
                        item.account_id.clone(),
                        item.thread_id.clone(),
                        ThreadTriageAction::MoveToTrash,
                    ),
                )
            };
            tooltip_icon_button(
                icons::IconKind::Delete,
                icons::ICON_SIZE_SM,
                button_size,
                label,
                IconButtonStyle::Danger { focused },
                Some(msg),
                tooltip::Position::Top,
            )
        }
    }
}

/// Renders quiet static initial-sync skeleton rows (zero loading text, zero pulsing animations).
pub(super) fn view_skeleton_rows<'a>() -> Element<'a, Message> {
    let widths = [
        (160.0_f32, 340.0_f32),
        (132.0, 290.0),
        (184.0, 380.0),
        (144.0, 310.0),
        (168.0, 350.0),
        (124.0, 270.0),
    ];

    let mut col = column![].width(Fill);
    for (w1, w2) in widths.into_iter().take(SKELETON_ROW_COUNT) {
        let dot_spacer = space().width(tokens::UNREAD_DOT_SIZE);
        let avatar_bar = container(space())
            .width(tokens::AVATAR_ROW_SIZE)
            .height(tokens::AVATAR_ROW_SIZE)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::SURFACE_WELL)),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: tokens::RADIUS_FULL.into(),
                },
                ..container::Style::default()
            });

        let bar_1 = skeleton_bar(w1, 12.0);
        let bar_2 = skeleton_bar(w2, 10.0);
        let bar_time = skeleton_bar(42.0, 10.0);

        let lines = column![
            row![bar_1, space().width(Fill), bar_time].align_y(Alignment::Center),
            bar_2,
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        let band = container(
            row![dot_spacer, avatar_bar, lines]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Center)
                .width(Fill),
        )
        .width(Fill)
        .height(tokens::THREAD_ROW_HEIGHT)
        .center_y(tokens::THREAD_ROW_HEIGHT)
        .padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: tokens::SPACE_1,
            right: tokens::SPACE_1,
        });

        col = col.push(band).push(hairline_rule());
    }

    col.into()
}

fn skeleton_bar<'a>(width: f32, height: f32) -> Element<'a, Message> {
    container(space())
        .width(width)
        .height(height)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::ROUNDED_XS.into(),
            },
            ..container::Style::default()
        })
        .into()
}
