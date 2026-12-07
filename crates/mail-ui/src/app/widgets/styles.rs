//! Icon buttons, focus rings, Send pill, tooltips, loading bars, and scrollbars.

use iced::widget::{button, column, container, row, scrollable, space, text, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding, Shadow};

use super::buttons::{
    danger_icon_button_style, icon_button_style, primary_pill_style, triage_icon_button_style,
};
use crate::app::Message;
use crate::theme::{icons, tokens};

/// Visual style variant for a tooltip-wrapped icon button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum IconButtonStyle {
    Normal {
        active: bool,
        focused: bool,
    },
    Triage {
        active: bool,
        focused: bool,
        warning_tint: bool,
    },
    Danger {
        focused: bool,
    },
}

/// Builds a tooltip-wrapped icon button with responsive hit target and hover/focus states.
pub(in crate::app) fn tooltip_icon_button<'a>(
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

    let ring_focused = on_press.is_some()
        && match style {
            IconButtonStyle::Normal { focused, .. }
            | IconButtonStyle::Triage { focused, .. }
            | IconButtonStyle::Danger { focused } => focused,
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
        IconButtonStyle::Normal { active, .. } => icon_button_style(active, status),
        IconButtonStyle::Triage { active, .. } => triage_icon_button_style(active, status),
        IconButtonStyle::Danger { .. } => danger_icon_button_style(status),
    })
    .on_press_maybe(on_press);

    tooltip(
        focus_ring(btn, ring_focused),
        tooltip_label(label),
        position,
    )
    .style(|_theme| icon_tooltip_style())
    .into()
}

/// Shared keyboard focus ring style: `2px PRIMARY` at a `2px` padding offset when focused.
pub(in crate::app) fn focus_ring_style(focused: bool) -> container::Style {
    focus_ring_style_with_radius(focused, tokens::RADIUS_SM)
}

/// Pill-shaped keyboard focus ring style: `2px PRIMARY` at `RADIUS_FULL` when focused.
pub(in crate::app) fn focus_ring_pill_style(focused: bool) -> container::Style {
    focus_ring_style_with_radius(focused, tokens::RADIUS_FULL)
}

fn focus_ring_style_with_radius(focused: bool, radius: f32) -> container::Style {
    container::Style {
        background: None,
        border: Border {
            color: if focused {
                tokens::PRIMARY
            } else {
                Color::TRANSPARENT
            },
            width: tokens::FOCUS_RING_WIDTH,
            radius: radius.into(),
        },
        ..container::Style::default()
    }
}

/// Wraps any control in the shared keyboard focus ring (`2px PRIMARY` at a `2px` offset).
///
/// Padding is always reserved so becoming focused never shifts the layout.
pub(in crate::app) fn focus_ring<'a>(
    content: impl Into<Element<'a, Message>>,
    focused: bool,
) -> Element<'a, Message> {
    container(content)
        .padding(tokens::FOCUS_RING_OFFSET)
        .style(move |_theme| focus_ring_style(focused))
        .into()
}

/// Pill-shaped keyboard focus ring (`2px PRIMARY` at a `2px` offset) for full-radius pills.
pub(in crate::app) fn focus_ring_pill<'a>(
    content: impl Into<Element<'a, Message>>,
    focused: bool,
) -> Element<'a, Message> {
    container(content)
        .padding(tokens::FOCUS_RING_OFFSET)
        .style(move |_theme| focus_ring_pill_style(focused))
        .into()
}

/// Primary Send pill shared by the Composer and the inline Quick Reply dock.
pub(in crate::app) fn send_pill<'a>(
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
        if enabled {
            primary_pill_style(status)
        } else {
            send_pill_style(status)
        }
    });
    if enabled {
        // A PRIMARY border on the PRIMARY fill is invisible; the ring belongs outside the pill.
        focus_ring_pill(btn.on_press(on_press), focused)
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

fn tooltip_label<'a>(label: &'static str) -> Element<'a, Message> {
    text(label)
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_PRIMARY)
        .into()
}

pub(in crate::app) fn icon_tooltip_style() -> container::Style {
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

/// Shared embedded vertical scrollbar reserving a dedicated lane so content never overlaps.
pub(in crate::app) fn quiet_vertical_scrollbar() -> scrollable::Direction {
    scrollable::Direction::Vertical(
        scrollable::Scrollbar::new()
            .width(6.0)
            .scroller_width(4.0)
            .margin(0.0)
            .spacing(4.0),
    )
}

/// Static full-width `2px PRIMARY` loading bar (MOTION 1: no loop, no tick subscription).
pub(in crate::app) fn view_loading_bar<'a>() -> Element<'a, Message> {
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
pub(in crate::app) fn view_loading_status<'a>(label: &'a str) -> Element<'a, Message> {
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

pub(in crate::app) fn quiet_scrollbar_style(status: scrollable::Status) -> scrollable::Style {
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
