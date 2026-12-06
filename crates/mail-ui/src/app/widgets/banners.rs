//! Error, warning, info, and outbox status banners.

use iced::widget::{container, row, text, tooltip};
use iced::{Alignment, Background, Border, Element, Fill, Padding};
use mail_core::domain::{OutboxItem, OutboxState};

use super::styles::{IconButtonStyle, icon_tooltip_style, tooltip_icon_button};
use crate::app::Message;
use crate::theme::{icons, tokens};

pub(in crate::app) fn view_error_banner(error_text: &str) -> Element<'_, Message> {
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
pub(in crate::app) fn view_warning_banner<'a>(label: String) -> Element<'a, Message> {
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
pub(in crate::app) fn view_info_banner_with_action<'a>(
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
pub(in crate::app) fn view_outbox_banner<'a>(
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
