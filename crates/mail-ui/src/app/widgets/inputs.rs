//! Labels, TLS rows, badges, toggles, rules, and text/pick-list inputs.

use iced::overlay::menu;
use iced::widget::{button, column, container, pick_list, row, rule, space, text, text_input};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding, Shadow};
use mail_core::domain::TlsMode;

use super::buttons::preset_button_style;
use super::styles::focus_ring;
use crate::app::Message;
use crate::theme::{icons, tokens};

pub(in crate::app) fn account_monogram(display_name: &str) -> String {
    display_name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| String::from("M"))
}

pub(in crate::app) fn field_label<'a>(label: &'static str) -> Element<'a, Message> {
    text(label)
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_SECONDARY)
        .into()
}

pub(in crate::app) fn tls_mode_row<'a>(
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
        .style(move |_theme, status| preset_button_style(active, false, status))
        .on_press_maybe((!disabled).then(|| on_select(mode)));
        r = r.push(focus_ring(btn, !disabled && focused_mode == Some(mode)));
    }
    column![field_label("TLS"), r]
        .spacing(tokens::SPACE_1)
        .width(Fill)
        .into()
}

pub(in crate::app) fn inline_status_strip<'a>(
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

pub(in crate::app) fn default_identity_badge<'a>() -> Element<'a, Message> {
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
pub(in crate::app) fn toggle_switch<'a>(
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
        .align_x(if on { Alignment::End } else { Alignment::Start })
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

pub(in crate::app) fn hairline_rule<'a>() -> Element<'a, Message> {
    rule::horizontal(tokens::HAIRLINE_WIDTH)
        .style(|_theme| rule::Style {
            color: tokens::BORDER_HAIRLINE,
            radius: tokens::RADIUS_NONE.into(),
            fill_mode: rule::FillMode::Full,
            snap: true,
        })
        .into()
}

pub(in crate::app) fn input_style(status: text_input::Status) -> text_input::Style {
    let (bg, border_color, border_width) = match status {
        text_input::Status::Focused { .. } => (
            tokens::SURFACE_PURE,
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
        ),
        text_input::Status::Hovered => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_input::Status::Active => (
            tokens::CANVAS,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_input::Status::Disabled => (
            tokens::SURFACE_WELL,
            tokens::BORDER_HAIRLINE,
            tokens::HAIRLINE_WIDTH,
        ),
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

pub(in crate::app) fn pick_list_style(status: pick_list::Status) -> pick_list::Style {
    let (bg, border_color, border_width) = match status {
        pick_list::Status::Opened { .. } => (
            tokens::SURFACE_PURE,
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
        ),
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

pub(in crate::app) fn pick_list_menu_style() -> menu::Style {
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
