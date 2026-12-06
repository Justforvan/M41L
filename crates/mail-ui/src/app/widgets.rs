//! Reusable Light Calm UI widgets and Iced component style functions.

use iced::overlay::menu;
use iced::widget::{
    button, column, container, pick_list, row, rule, scrollable, space, text, text_input, tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding, Shadow};
use mail_core::domain::{OutboxItem, OutboxState, TlsMode};

use super::Message;
use crate::theme::{icons, tokens};

/// Visual style variant for a tooltip-wrapped icon button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IconButtonStyle {
    Normal { active: bool, focused: bool },
    Triage {
        active: bool,
        focused: bool,
        warning_tint: bool,
    },
    Danger { focused: bool },
}

/// Builds a tooltip-wrapped icon button with responsive hit target and hover/focus states.
pub(super) fn tooltip_icon_button<'a>(
    kind: icons::IconKind,
    icon_size: f32,
    button_size: f32,
    label: &'static str,
    style: IconButtonStyle,
    on_press: Option<Message>,
    position: tooltip::Position,
) -> Element<'a, Message> {
    let icon_color = if on_press.is_none() {
        tokens::INK_MUTED
    } else {
        match style {
            IconButtonStyle::Normal { active: true, .. } => tokens::PRIMARY_STRONG,
            IconButtonStyle::Normal { active: false, .. } => tokens::INK_PRIMARY,
            IconButtonStyle::Triage {
                active: true,
                warning_tint: true,
                ..
            } => tokens::WARNING,
            IconButtonStyle::Triage { active: true, .. } => tokens::PRIMARY_STRONG,
            IconButtonStyle::Triage { active: false, .. } => tokens::INK_PRIMARY,
            IconButtonStyle::Danger { .. } => tokens::DANGER,
        }
    };

    let btn = button(
        container(icons::icon(kind, icon_size, icon_color))
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill),
    )
    .width(button_size)
    .height(button_size)
    .style(move |_theme, status| match style {
        IconButtonStyle::Normal { active, focused } => {
            icon_button_style(active, focused, status)
        }
        IconButtonStyle::Triage {
            active, focused, ..
        } => triage_icon_button_style(active, focused, status),
        IconButtonStyle::Danger { focused } => danger_icon_button_style(focused, status),
    })
    .on_press_maybe(on_press);

    tooltip(btn, tooltip_label(label), position)
        .style(|_theme| icon_tooltip_style())
        .into()
}

/// Shared keyboard focus ring style: `2px PRIMARY` at a `2px` padding offset when focused.
pub(super) fn focus_ring_style(focused: bool) -> container::Style {
    container::Style {
        background: None,
        border: Border {
            color: if focused {
                tokens::PRIMARY
            } else {
                Color::TRANSPARENT
            },
            width: tokens::FOCUS_RING_WIDTH,
            radius: tokens::RADIUS_SM.into(),
        },
        ..container::Style::default()
    }
}

/// Wraps any control in the shared keyboard focus ring (`2px PRIMARY` at a `2px` offset).
///
/// Padding is always reserved so becoming focused never shifts the layout.
pub(super) fn focus_ring<'a>(
    content: impl Into<Element<'a, Message>>,
    focused: bool,
) -> Element<'a, Message> {
    container(content)
        .padding(tokens::FOCUS_RING_OFFSET)
        .style(move |_theme| focus_ring_style(focused))
        .into()
}

/// Primary Send pill shared by the Composer and the inline Quick Reply dock.
pub(super) fn send_pill<'a>(
    enabled: bool,
    sending: bool,
    focused: bool,
    disabled_reason: Option<&'static str>,
    on_press: Message,
) -> Element<'a, Message> {
    let label = if sending { "Sending" } else { "Send" };
    let ink = if enabled {
        tokens::ON_PRIMARY
    } else {
        tokens::INK_MUTED
    };
    let btn = button(
        row![
            icons::icon(icons::IconKind::Send, icons::ICON_SIZE_SM, ink),
            text(label)
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(ink),
        ]
        .height(Fill)
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .height(tokens::MIN_TAP_TARGET)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(move |_theme, status| {
        let mut style = if enabled {
            primary_pill_style(status)
        } else {
            send_pill_style(status)
        };
        if focused {
            style.border = Border {
                color: tokens::PRIMARY,
                width: tokens::FOCUS_RING_WIDTH,
                radius: tokens::RADIUS_FULL.into(),
            };
        }
        style
    });
    if enabled {
        btn.on_press(on_press).into()
    } else {
        let disabled: Element<'a, Message> = btn.on_press_maybe(None).into();
        match disabled_reason {
            Some(reason) => tooltip(disabled, tooltip_label(reason), tooltip::Position::Top)
                .style(|_theme| icon_tooltip_style())
                .into(),
            None => disabled,
        }
    }
}

fn send_pill_style(_status: button::Status) -> button::Style {
    button::Style {
        background: Some(Background::Color(tokens::SURFACE_WELL)),
        text_color: tokens::INK_MUTED,
        border: Border {
            color: tokens::BORDER_HAIRLINE,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn view_error_banner(error_text: &str) -> Element<'_, Message> {
    container(
        row![
            icons::icon(icons::IconKind::Alert, icons::ICON_SIZE, tokens::DANGER),
            text(error_text)
                .size(tokens::BODY_MD.size)
                .line_height(tokens::BODY_MD.line_height)
                .font(tokens::BODY_MD.font)
                .color(tokens::DANGER),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .width(Fill)
    .padding(Padding {
        top: tokens::SPACE_3,
        bottom: tokens::SPACE_3,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::DANGER_SOFT)),
        border: Border {
            color: tokens::DANGER,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_MD.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// Progressive Status Banner: flat full-width warning strip (`Offline` / `Offline · N`), no controls.
pub(super) fn view_warning_banner<'a>(label: String) -> Element<'a, Message> {
    container(
        row![
            icons::icon(icons::IconKind::Alert, icons::ICON_SIZE, tokens::WARNING),
            text(label)
                .size(tokens::BODY_MD.size)
                .line_height(tokens::BODY_MD.line_height)
                .font(tokens::BODY_MD.font)
                .color(tokens::WARNING),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .width(Fill)
    .padding(Padding {
        top: tokens::SPACE_3,
        bottom: tokens::SPACE_3,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::WARNING_SOFT)),
        border: Border {
            color: tokens::WARNING,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_MD.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// Progressive Status Banner: flat info strip with a trailing tooltip-wrapped action icon button.
pub(super) fn view_info_banner_with_action<'a>(
    label: &'a str,
    action_icon: icons::IconKind,
    action_tooltip: &'static str,
    on_action: Message,
    button_size: f32,
) -> Element<'a, Message> {
    let retry_btn = tooltip_icon_button(
        action_icon,
        icons::ICON_SIZE_SM,
        button_size,
        action_tooltip,
        IconButtonStyle::Normal {
            active: true,
            focused: false,
        },
        Some(on_action),
        tooltip::Position::Top,
    );

    container(
        row![
            icons::icon(icons::IconKind::Alert, icons::ICON_SIZE, tokens::INFO),
            text(label)
                .size(tokens::BODY_MD.size)
                .line_height(tokens::BODY_MD.line_height)
                .font(tokens::BODY_MD.font)
                .color(tokens::INFO)
                .width(Fill),
            retry_btn,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill),
    )
    .width(Fill)
    .padding(Padding {
        top: tokens::SPACE_2,
        bottom: tokens::SPACE_2,
        left: tokens::SPACE_4,
        right: tokens::SPACE_2,
    })
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::INFO_SOFT)),
        border: Border {
            color: tokens::INFO,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_MD.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// Progressive Outbox banner for the oldest `Failed`/`Uncertain` item: terse subject copy,
/// SMTP code/class tooltip, and icon-only Retry/Edit/Discard actions.
pub(super) fn view_outbox_banner<'a>(
    item: &'a OutboxItem,
    retryable: bool,
    retry_focused: bool,
    button_size: f32,
) -> Element<'a, Message> {
    let (label, fg, bg) = match item.state {
        OutboxState::Uncertain => ("Uncertain", tokens::WARNING, tokens::WARNING_SOFT),
        _ => ("Failed", tokens::DANGER, tokens::DANGER_SOFT),
    };
    let subject = item.subject.trim();
    let label_text = if subject.is_empty() {
        format!("{label}: (no subject)")
    } else {
        format!("{label}: {subject}")
    };
    let locally_failed = item.error_class.as_deref() == Some("local_persist_failed");
    let detail = if locally_failed {
        String::from("Delivered, but not saved locally. Use Edit or Discard.")
    } else {
        match (item.error_code, item.error_class.as_deref()) {
            (Some(code), Some(class)) => format!("{code} · {class}"),
            (None, Some(class)) => class.to_owned(),
            (Some(code), None) => code.to_string(),
            (None, None) => String::new(),
        }
    };

    let label_el: Element<'a, Message> = text(label_text)
        .size(tokens::BODY_MD.size)
        .line_height(tokens::BODY_MD.line_height)
        .font(tokens::BODY_MD.font)
        .color(fg)
        .width(Fill)
        .into();
    let label_el = if detail.is_empty() {
        label_el
    } else {
        tooltip(
            label_el,
            text(detail)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_PRIMARY),
            tooltip::Position::Top,
        )
        .style(|_theme| icon_tooltip_style())
        .into()
    };

    let retry = tooltip_icon_button(
        icons::IconKind::Sync,
        icons::ICON_SIZE_SM,
        button_size,
        "Retry",
        IconButtonStyle::Triage {
            active: false,
            focused: retry_focused,
            warning_tint: false,
        },
        Some(Message::RetryOutboxRequested(item.outbox_id.clone())),
        tooltip::Position::Top,
    );
    let edit = tooltip_icon_button(
        icons::IconKind::Compose,
        icons::ICON_SIZE_SM,
        button_size,
        "Edit",
        IconButtonStyle::Triage {
            active: false,
            focused: false,
            warning_tint: false,
        },
        Some(Message::EditOutboxRequested(item.outbox_id.clone())),
        tooltip::Position::Top,
    );
    let discard = tooltip_icon_button(
        icons::IconKind::Delete,
        icons::ICON_SIZE_SM,
        button_size,
        "Discard",
        IconButtonStyle::Danger { focused: false },
        Some(Message::DiscardOutboxRequested(item.outbox_id.clone())),
        tooltip::Position::Top,
    );

    let mut actions = row![
        icons::icon(icons::IconKind::Alert, icons::ICON_SIZE, fg),
        label_el,
    ];
    if retryable {
        actions = actions.push(retry);
    }
    actions = actions.push(edit).push(discard);

    container(
        actions
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill),
    )
    .width(Fill)
    .padding(Padding {
        top: tokens::SPACE_2,
        bottom: tokens::SPACE_2,
        left: tokens::SPACE_4,
        right: tokens::SPACE_2,
    })
    .style(move |_theme| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: fg,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_MD.into(),
        },
        ..container::Style::default()
    })
    .into()
}

pub(super) fn account_monogram(display_name: &str) -> String {
    display_name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| String::from("M"))
}

pub(super) fn field_label<'a>(label: &'static str) -> Element<'a, Message> {
    text(label)
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_SECONDARY)
        .into()
}

pub(super) fn tls_mode_row<'a>(
    current: TlsMode,
    disabled: bool,
    window_width: f32,
    focused_mode: Option<TlsMode>,
    on_select: impl Fn(TlsMode) -> Message + Copy + 'a,
) -> Element<'a, Message> {
    let options = [
        (TlsMode::ImplicitTls, "SSL/TLS"),
        (TlsMode::RequiredStartTls, "STARTTLS"),
    ];
    let mut r = row![].spacing(tokens::SPACE_2).width(Fill);
    for (mode, label) in options {
        let active = current == mode;
        let btn = button(
            container(
                text(label)
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .width(Fill)
            .center_x(Fill),
        )
        .width(Fill)
        .height(tokens::tap_height(window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| {
            preset_button_style(active, focused_mode == Some(mode), status)
        })
        .on_press_maybe((!disabled).then(|| on_select(mode)));
        r = r.push(btn);
    }
    column![field_label("TLS"), r]
        .spacing(tokens::SPACE_1)
        .width(Fill)
        .into()
}

pub(super) fn inline_status_strip<'a>(
    kind: icons::IconKind,
    label: &'a str,
    fg: Color,
    bg: Color,
) -> Element<'a, Message> {
    container(
        row![
            icons::icon(kind, icons::ICON_SIZE_SM, fg),
            text(label)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(fg),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .padding(Padding {
        top: tokens::SPACE_1,
        bottom: tokens::SPACE_1,
        left: tokens::SPACE_3,
        right: tokens::SPACE_3,
    })
    .style(move |_theme| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: fg,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_XS.into(),
        },
        ..container::Style::default()
    })
    .into()
}

pub(super) fn default_identity_badge<'a>() -> Element<'a, Message> {
    container(
        row![
            icons::icon(
                icons::IconKind::Check,
                icons::ICON_SIZE_SM,
                tokens::PRIMARY_STRONG,
            ),
            text("Default")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::PRIMARY_STRONG),
        ]
        .spacing(tokens::SPACE_1)
        .align_y(Alignment::Center),
    )
    .padding(Padding {
        top: tokens::SPACE_1,
        bottom: tokens::SPACE_1,
        left: tokens::SPACE_2,
        right: tokens::SPACE_3,
    })
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::PRIMARY_SOFT)),
        border: Border {
            color: tokens::PRIMARY,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_XS.into(),
        },
        ..container::Style::default()
    })
    .into()
}

/// 44x24 full-radius mute switch: `BORDER_CONTROL` off, `PRIMARY` on, `SURFACE_PURE` thumb.
pub(super) fn toggle_switch<'a>(
    on: bool,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let thumb = container(space())
        .width(Length::Fixed(18.0))
        .height(Length::Fixed(18.0))
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_PURE)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

    let track = container(thumb)
        .width(Length::Fixed(44.0))
        .height(Length::Fixed(24.0))
        .padding(3)
        .align_x(if on {
            Alignment::End
        } else {
            Alignment::Start
        })
        .align_y(Alignment::Center)
        .style(move |_theme| container::Style {
            background: Some(Background::Color(if on {
                tokens::PRIMARY
            } else {
                tokens::BORDER_CONTROL
            })),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

    button(track)
        .width(Length::Fixed(44.0))
        .height(Length::Fixed(24.0))
        .padding(0)
        .style(|_theme, status| toggle_button_style(status))
        .on_press_maybe(on_press)
        .into()
}

fn toggle_button_style(status: button::Status) -> button::Style {
    let active = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: None,
        text_color: tokens::INK_PRIMARY,
        border: Border {
            color: if active {
                tokens::PRIMARY
            } else {
                Color::TRANSPARENT
            },
            width: if active { 2.0 } else { 0.0 },
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn hairline_rule<'a>() -> Element<'a, Message> {
    rule::horizontal(tokens::HAIRLINE_WIDTH)
        .style(|_theme| rule::Style {
            color: tokens::BORDER_HAIRLINE,
            radius: tokens::RADIUS_NONE.into(),
            fill_mode: rule::FillMode::Full,
            snap: true,
        })
        .into()
}

fn tooltip_label<'a>(label: &'static str) -> Element<'a, Message> {
    text(label)
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_PRIMARY)
        .into()
}

pub(super) fn icon_tooltip_style() -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens::SURFACE_PURE)),
        border: Border {
            color: tokens::BORDER_HAIRLINE,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_XS.into(),
        },
        ..container::Style::default()
    }
}

pub(super) fn preset_button_style(
    selected: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    if status == button::Status::Disabled {
        return button::Style {
            background: Some(Background::Color(if selected {
                tokens::PRIMARY_SOFT
            } else {
                tokens::SURFACE_WELL
            })),
            text_color: tokens::INK_MUTED,
            border: Border {
                color: if selected {
                    tokens::BORDER_CONTROL
                } else {
                    tokens::BORDER_HAIRLINE
                },
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_SM.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        };
    }

    let background = if selected {
        Some(Background::Color(tokens::PRIMARY_SOFT))
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(Background::Color(tokens::SURFACE_WELL))
    } else {
        Some(Background::Color(tokens::CANVAS))
    };

    let (border_color, border_width, text_color) = if focused {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH, tokens::INK_PRIMARY)
    } else if selected {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH, tokens::PRIMARY_STRONG)
    } else {
        (tokens::BORDER_CONTROL, tokens::HAIRLINE_WIDTH, tokens::INK_PRIMARY)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn primary_pill_style(status: button::Status) -> button::Style {
    match status {
        button::Status::Disabled => button::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            text_color: tokens::INK_MUTED,
            border: Border {
                color: tokens::BORDER_CONTROL,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(Background::Color(tokens::PRIMARY_STRONG)),
            text_color: tokens::ON_PRIMARY,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        button::Status::Active => button::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            text_color: tokens::ON_PRIMARY,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
    }
}

pub(super) fn secondary_button_style(status: button::Status) -> button::Style {
    let (background, border_color, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => (
            Some(Background::Color(tokens::SURFACE_WELL)),
            tokens::BORDER_CONTROL,
            tokens::INK_PRIMARY,
        ),
        button::Status::Active => (
            Some(Background::Color(tokens::CANVAS)),
            tokens::BORDER_CONTROL,
            tokens::INK_PRIMARY,
        ),
        button::Status::Disabled => (
            Some(Background::Color(tokens::SURFACE_WELL)),
            tokens::BORDER_HAIRLINE,
            tokens::INK_MUTED,
        ),
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn icon_button_style(active: bool, focused: bool, status: button::Status) -> button::Style {
    let (background, border_color, border_width, text_color) = if active {
        (
            Some(Background::Color(tokens::PRIMARY_SOFT)),
            tokens::PRIMARY,
            tokens::HAIRLINE_WIDTH,
            tokens::PRIMARY_STRONG,
        )
    } else {
        match status {
            button::Status::Hovered | button::Status::Pressed => (
                Some(Background::Color(tokens::SURFACE_WELL)),
                Color::TRANSPARENT,
                0.0,
                tokens::INK_PRIMARY,
            ),
            button::Status::Active => (None, Color::TRANSPARENT, 0.0, tokens::INK_PRIMARY),
            button::Status::Disabled => (None, Color::TRANSPARENT, 0.0, tokens::INK_MUTED),
        }
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (border_color, border_width)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn triage_icon_button_style(
    active: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => (
            Some(Background::Color(tokens::SURFACE_PURE)),
            if active {
                tokens::PRIMARY_STRONG
            } else {
                tokens::INK_PRIMARY
            },
        ),
        button::Status::Active => (
            None,
            if active {
                tokens::PRIMARY_STRONG
            } else {
                tokens::INK_PRIMARY
            },
        ),
        button::Status::Disabled => (None, tokens::INK_MUTED),
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn danger_icon_button_style(focused: bool, status: button::Status) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => (
            Some(Background::Color(tokens::DANGER_SOFT)),
            tokens::DANGER,
        ),
        button::Status::Active => (None, tokens::DANGER),
        button::Status::Disabled => (None, tokens::INK_MUTED),
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn modal_cancel_button_style(focused: bool, status: button::Status) -> button::Style {
    let mut style = secondary_button_style(status);
    if focused && status != button::Status::Disabled {
        style.border.color = tokens::PRIMARY;
        style.border.width = tokens::FOCUS_RING_WIDTH;
    }
    style
}

pub(super) fn danger_pill_style(focused: bool, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed | button::Status::Disabled => {
            tokens::DANGER_STRONG
        }
        button::Status::Active => tokens::DANGER,
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color: tokens::ON_PRIMARY,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn modal_primary_pill_style(
    focused: bool,
    status: button::Status,
) -> button::Style {
    let mut style = primary_pill_style(status);
    if focused && status != button::Status::Disabled {
        style.border.color = tokens::PRIMARY;
        style.border.width = tokens::FOCUS_RING_WIDTH;
    }
    style
}

pub(super) fn disclosure_button_style(status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };

    button::Style {
        background,
        text_color: tokens::INK_SECONDARY,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(super) fn input_style(status: text_input::Status) -> text_input::Style {
    let (bg, border_color, border_width) = match status {
        text_input::Status::Focused { .. } => {
            (tokens::SURFACE_PURE, tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
        }
        text_input::Status::Hovered => {
            (tokens::SURFACE_WELL, tokens::BORDER_CONTROL, tokens::HAIRLINE_WIDTH)
        }
        text_input::Status::Active => {
            (tokens::CANVAS, tokens::BORDER_CONTROL, tokens::HAIRLINE_WIDTH)
        }
        text_input::Status::Disabled => {
            (tokens::SURFACE_WELL, tokens::BORDER_HAIRLINE, tokens::HAIRLINE_WIDTH)
        }
    };

    text_input::Style {
        background: Background::Color(bg),
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        icon: tokens::INK_MUTED,
        placeholder: tokens::INK_MUTED,
        value: tokens::INK_PRIMARY,
        selection: tokens::PRIMARY_SOFT,
    }
}

pub(super) fn pick_list_style(status: pick_list::Status) -> pick_list::Style {
    let (bg, border_color, border_width) = match status {
        pick_list::Status::Opened { .. } => {
            (tokens::SURFACE_PURE, tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
        }
        pick_list::Status::Hovered => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        pick_list::Status::Active => (
            tokens::CANVAS,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
    };

    pick_list::Style {
        text_color: tokens::INK_PRIMARY,
        placeholder_color: tokens::INK_MUTED,
        handle_color: tokens::INK_SECONDARY,
        background: Background::Color(bg),
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
    }
}

pub(super) fn pick_list_menu_style() -> menu::Style {
    menu::Style {
        background: Background::Color(tokens::SURFACE_PURE),
        border: Border {
            color: tokens::BORDER_HAIRLINE,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_SM.into(),
        },
        text_color: tokens::INK_PRIMARY,
        selected_text_color: tokens::PRIMARY_STRONG,
        selected_background: Background::Color(tokens::PRIMARY_SOFT),
        shadow: tokens::LAYER_3_SHADOW,
    }
}

/// Shared embedded vertical scrollbar reserving a dedicated lane so content never overlaps.
pub(super) fn quiet_vertical_scrollbar() -> scrollable::Direction {
    scrollable::Direction::Vertical(
        scrollable::Scrollbar::new()
            .width(6.0)
            .scroller_width(4.0)
            .margin(0.0)
            .spacing(4.0),
    )
}

/// Static full-width `2px PRIMARY` loading bar (MOTION 1: no loop, no tick subscription).
pub(super) fn view_loading_bar<'a>() -> Element<'a, Message> {
    container(space())
        .width(Fill)
        .height(tokens::LOADING_BAR_HEIGHT)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        })
        .into()
}

/// Calm loading indicator combining a static `2px` progress bar with contextual status text.
pub(super) fn view_loading_status<'a>(label: &'a str) -> Element<'a, Message> {
    column![
        view_loading_bar(),
        text(label)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_SECONDARY),
    ]
    .spacing(tokens::SPACE_2)
    .width(Fill)
    .into()
}

pub(super) fn quiet_scrollbar_style(status: scrollable::Status) -> scrollable::Style {
    let scroller_color = match status {
        scrollable::Status::Active { .. } => tokens::BORDER_HAIRLINE,
        scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered: true,
            ..
        }
        | scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged: true,
            ..
        } => tokens::BORDER_CONTROL,
        scrollable::Status::Hovered { .. } | scrollable::Status::Dragged { .. } => {
            tokens::BORDER_HAIRLINE
        }
    };

    let rail = scrollable::Rail {
        background: None,
        border: Border::default(),
        scroller: scrollable::Scroller {
            background: Background::Color(scroller_color),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
        },
    };

    scrollable::Style {
        container: container::Style::default(),
        vertical_rail: rail,
        horizontal_rail: rail,
        gap: None,
        auto_scroll: scrollable::AutoScroll {
            background: Background::Color(tokens::SURFACE_PURE),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            icon: tokens::INK_MUTED,
        },
    }
}
