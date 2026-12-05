//! Composer view: full-width plain-text sheet with hairline field rows and one primary CTA.

use std::fmt;

use iced::widget::{
    button, column, container, pick_list, row, scrollable, space, text, text_editor, text_input,
    tooltip, Id,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding, Shadow};
use mail_core::domain::{DraftAttachment, SenderIdentity, SenderIdentityId};
use mail_render::attachments::format_attachment_size;

use super::{ComposerField, ComposerFocus, ComposerSaveStatus, ComposerState};
use crate::app::widgets::{
    IconButtonStyle, field_label, hairline_rule, input_style, pick_list_menu_style,
    pick_list_style, quiet_scrollbar_style, tooltip_icon_button,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentityChoice {
    identity_id: SenderIdentityId,
    label: String,
}

impl fmt::Display for IdentityChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl AppState {
    pub(in crate::app) fn view_composer(&self) -> Element<'_, Message> {
        let Some(composer) = self.composer.as_ref() else {
            return container(space()).into();
        };
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let button_size = tokens::icon_button_size(self.window_width);
        let focus = composer.focus;

        let back_enabled = !composer.discarding;
        let back_btn = tooltip_icon_button(
            icons::IconKind::Back,
            icons::ICON_SIZE,
            button_size,
            "Back",
            IconButtonStyle::Triage {
                active: false,
                focused: back_enabled && focus == Some(ComposerFocus::Back),
                warning_tint: false,
            },
            back_enabled.then_some(Message::ComposerBack),
            iced::widget::tooltip::Position::Bottom,
        );

        let saved_label: Element<'_, Message> = if composer.save_status
            == ComposerSaveStatus::Saved
            && !composer.dirty
            && !composer.preparing
        {
            text("Saved")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED)
                .into()
        } else {
            space().into()
        };

        let top_bar = row![back_btn, space().width(Fill), saved_label]
            .align_y(Alignment::Center)
            .width(Fill);

        let mut root = column![top_bar, hairline_rule()]
            .spacing(tokens::SPACE_3)
            .width(Fill)
            .height(Fill);

        if let Some(banner) = self.view_error_banner() {
            root = root.push(banner);
        }

        if composer.preparing {
            root = root.push(
                container(
                    text("Opening draft")
                        .size(tokens::BODY_LG.size)
                        .line_height(tokens::BODY_LG.line_height)
                        .font(tokens::BODY_LG.font)
                        .color(tokens::INK_MUTED),
                )
                .width(Fill)
                .padding(Padding {
                    top: tokens::SPACE_8,
                    bottom: 0.0,
                    left: 0.0,
                    right: 0.0,
                }),
            );
            return container(root)
                .width(Fill)
                .height(Fill)
                .padding(Padding {
                    top: tokens::CANVAS_GUTTER_TOP,
                    bottom: tokens::SPACE_6,
                    left: gutter_x,
                    right: gutter_x,
                })
                .into();
        }

        let mut middle = column![].spacing(tokens::SPACE_3).width(Fill);
        middle = middle.push(self.view_composer_from_row(composer));
        middle = middle.push(hairline_rule());
        middle = middle.push(self.view_composer_recipient_row(
            "To",
            &composer.to_text,
            ComposerField::To,
            true,
            composer.to_input_id.clone(),
        ));
        middle = middle.push(hairline_rule());

        if composer.show_cc {
            middle = middle.push(self.view_composer_recipient_row(
                "Cc",
                &composer.cc_text,
                ComposerField::Cc,
                false,
                composer.cc_input_id.clone(),
            ));
            middle = middle.push(hairline_rule());
        }
        if composer.show_bcc {
            middle = middle.push(self.view_composer_recipient_row(
                "Bcc",
                &composer.bcc_text,
                ComposerField::Bcc,
                false,
                composer.bcc_input_id.clone(),
            ));
            middle = middle.push(hairline_rule());
        }

        let subject_input = text_input("Subject", &composer.subject)
            .id(composer.subject_input_id.clone())
            .on_input(|value| Message::ComposerFieldChanged(ComposerField::Subject, value))
            .size(tokens::BODY_LG.size)
            .line_height(tokens::BODY_LG.line_height)
            .font(tokens::BODY_LG.font)
            .padding(Padding {
                top: 10.0,
                bottom: 10.0,
                left: 0.0,
                right: 0.0,
            })
            .style(|_theme, status| composer_line_input_style(status));
        let subject_row = row![
            composer_field_label("Subject"),
            container(subject_input).width(Fill),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);
        middle = middle.push(subject_row);
        middle = middle.push(hairline_rule());

        let body = text_editor(&composer.body)
            .id(composer.body_id.clone())
            .placeholder("Write a message")
            .on_action(Message::ComposerBodyAction)
            .font(tokens::BODY_LG.font)
            .size(tokens::BODY_LG.size)
            .line_height(iced::widget::text::LineHeight::Absolute(tokens::BODY_LG.line_height))
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: 0.0,
                right: 0.0,
            })
            .min_height(240.0)
            .style(composer_body_style);
        middle = middle.push(body);

        if !composer.attachments.is_empty() {
            let mut attachments = column![].spacing(tokens::SPACE_2).width(Fill);
            for (index, attachment) in composer.attachments.iter().enumerate() {
                attachments = attachments.push(self.view_composer_attachment_row(
                    attachment,
                    button_size,
                    !composer.discarding,
                    focus == Some(ComposerFocus::AttachmentRemove(index)),
                ));
            }
            middle = middle.push(
                container(attachments)
                    .padding(Padding {
                        top: tokens::SPACE_2,
                        bottom: tokens::SPACE_2,
                        left: 0.0,
                        right: 0.0,
                    })
                    .width(Fill),
            );
        }

        let middle_scroll = scrollable(middle)
            .width(Fill)
            .height(Fill)
            .style(|_theme, status| quiet_scrollbar_style(status));
        root = root.push(middle_scroll);
        root = root.push(self.view_composer_bottom_bar(composer, button_size, focus));

        container(root)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x,
            })
            .into()
    }

    fn view_composer_from_row<'a>(
        &self,
        composer: &ComposerState,
    ) -> Element<'a, Message> {
        let identities: &[SenderIdentity] = self
            .snapshot
            .accounts
            .iter()
            .find(|account| account.account_id == composer.account_id)
            .map(|account| account.sender_identities.as_slice())
            .unwrap_or(&[]);
        let choices: Vec<IdentityChoice> = identities
            .iter()
            .map(|identity| IdentityChoice {
                identity_id: identity.identity_id.clone(),
                label: if identity.display_name.trim().is_empty() {
                    identity.email_address.clone()
                } else {
                    format!("{} <{}>", identity.display_name.trim(), identity.email_address)
                },
            })
            .collect();
        let selected = composer.from_identity.as_ref().and_then(|id| {
            choices
                .iter()
                .find(|choice| &choice.identity_id == id)
                .cloned()
        });
        let picker = pick_list(choices, selected, |choice: IdentityChoice| {
            Message::ComposerIdentitySelected(choice.identity_id)
        })
        .placeholder("From")
        .width(Fill)
        .padding(Padding {
            top: 6.0,
            bottom: 6.0,
            left: 0.0,
            right: 0.0,
        })
        .text_size(tokens::BODY_LG.size)
        .font(tokens::BODY_LG.font)
        .style(|_theme, status| pick_list_style(status))
        .menu_style(|_theme| pick_list_menu_style());
        let focused = composer.focus == Some(ComposerFocus::From);
        let picker_frame = container(picker)
            .width(Fill)
            .style(move |_theme| container::Style {
                border: Border {
                    color: if focused {
                        tokens::PRIMARY
                    } else {
                        Color::TRANSPARENT
                    },
                    width: if focused {
                        tokens::FOCUS_RING_WIDTH
                    } else {
                        0.0
                    },
                    radius: tokens::RADIUS_SM.into(),
                },
                ..container::Style::default()
            });

        row![
            composer_field_label("From"),
            picker_frame
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill)
        .into()
    }

    fn view_composer_recipient_row<'a>(
        &self,
        label: &'static str,
        value: &'a str,
        field: ComposerField,
        show_cc_bcc: bool,
        input_id: Id,
    ) -> Element<'a, Message> {
        let input = text_input("Recipients", value)
            .id(input_id)
            .on_input(move |value| Message::ComposerFieldChanged(field, value))
            .size(tokens::BODY_LG.size)
            .line_height(tokens::BODY_LG.line_height)
            .font(tokens::BODY_LG.font)
            .padding(Padding {
                top: 10.0,
                bottom: 10.0,
                left: 0.0,
                right: 0.0,
            })
            .style(|_theme, status| composer_line_input_style(status));

        let mut controls = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        if show_cc_bcc {
            let (cc_open, bcc_open, focus) = self
                .composer
                .as_ref()
                .map(|composer| (composer.show_cc, composer.show_bcc, composer.focus))
                .unwrap_or((false, false, None));
            controls = controls.push(composer_toggle(
                "Cc",
                Message::ComposerToggleCc,
                cc_open,
                focus == Some(ComposerFocus::CcToggle),
            ));
            controls = controls.push(composer_toggle(
                "Bcc",
                Message::ComposerToggleBcc,
                bcc_open,
                focus == Some(ComposerFocus::BccToggle),
            ));
        }

        row![
            composer_field_label(label),
            container(input).width(Fill),
            controls
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill)
        .into()
    }

    fn view_composer_attachment_row<'a>(
        &self,
        attachment: &'a DraftAttachment,
        button_size: f32,
        enabled: bool,
        focused: bool,
    ) -> Element<'a, Message> {
        let icon_color = if attachment.blob_available {
            tokens::INK_SECONDARY
        } else {
            tokens::WARNING
        };
        let filename = container(
            text(attachment.filename.as_str())
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_MEDIUM)
                .color(tokens::INK_PRIMARY)
                .wrapping(text::Wrapping::None),
        )
        .width(Fill)
        .clip(true);
        let mut meta = row![
            filename,
            text(format_attachment_size(attachment.size_bytes))
                .size(tokens::BODY_SM.size)
                .line_height(tokens::BODY_SM.line_height)
                .font(tokens::BODY_SM.font)
                .color(tokens::INK_MUTED),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill);
        if !attachment.blob_available {
            meta = meta.push(
                text("Unavailable")
                    .size(tokens::LABEL_SM.size)
                    .line_height(tokens::LABEL_SM.line_height)
                    .font(tokens::LABEL_SM.font)
                    .color(tokens::WARNING),
            );
        }

        let remove_btn = tooltip_icon_button(
            icons::IconKind::Delete,
            icons::ICON_SIZE_SM,
            button_size,
            "Remove attachment",
            IconButtonStyle::Danger { focused },
            enabled.then(|| {
                Message::ComposerRemoveAttachment(attachment.attachment_id.clone())
            }),
            iced::widget::tooltip::Position::Top,
        );

        container(
            row![
                icons::icon(icons::IconKind::Attach, icons::ICON_SIZE_SM, icon_color),
                container(meta).width(Fill),
                remove_btn,
            ]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill),
        )
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_2,
        })
        .width(Fill)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_SM.into(),
            },
            ..container::Style::default()
        })
        .into()
    }

    fn view_composer_bottom_bar<'a>(
        &self,
        composer: &ComposerState,
        button_size: f32,
        focus: Option<ComposerFocus>,
    ) -> Element<'a, Message> {
        let enabled = !composer.discarding;
        let attach = tooltip_icon_button(
            icons::IconKind::Attach,
            icons::ICON_SIZE,
            button_size,
            "Attach file",
            IconButtonStyle::Triage {
                active: false,
                focused: enabled && focus == Some(ComposerFocus::Attach),
                warning_tint: false,
            },
            (enabled && !composer.preparing).then_some(Message::ComposerAttachRequested),
            iced::widget::tooltip::Position::Top,
        );
        let discard = tooltip_icon_button(
            icons::IconKind::Discard,
            icons::ICON_SIZE,
            button_size,
            "Discard draft",
            IconButtonStyle::Danger {
                focused: enabled && focus == Some(ComposerFocus::Discard),
            },
            enabled.then_some(Message::ComposerDiscardRequested),
            iced::widget::tooltip::Position::Top,
        );

        let send_disabled = true;
        let send_pill = tooltip(
            button(
                row![
                    icons::icon(icons::IconKind::Send, icons::ICON_SIZE_SM, tokens::INK_MUTED),
                    text("Send")
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font)
                        .color(tokens::INK_MUTED),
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
            .style(move |_theme, status| send_pill_style(send_disabled, status))
            .on_press_maybe(None),
            text("Send will be available when the Outbox is ready")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_PRIMARY),
            iced::widget::tooltip::Position::Top,
        )
        .style(|_theme| crate::app::widgets::icon_tooltip_style());

        row![
            attach,
            discard,
            space().width(Fill),
            send_pill,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill)
        .into()
    }

}

fn composer_field_label(label: &'static str) -> Element<'static, Message> {
    container(field_label(label))
        .width(60.0)
        .align_x(iced::alignment::Horizontal::Left)
        .into()
}

fn composer_toggle(
    label: &'static str,
    message: Message,
    active: bool,
    focused: bool,
) -> Element<'static, Message> {
    button(
        text(label)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font),
    )
    .padding(Padding {
        top: 2.0,
        bottom: 2.0,
        left: tokens::SPACE_2,
        right: tokens::SPACE_2,
    })
    .style(move |_theme, status| composer_toggle_style(active, focused, status))
    .on_press(message)
    .into()
}

fn composer_toggle_style(active: bool, focused: bool, status: button::Status) -> button::Style {
    let mut style = crate::app::widgets::preset_button_style(active, status);
    if focused && status != button::Status::Disabled {
        style.border.color = tokens::PRIMARY;
        style.border.width = tokens::FOCUS_RING_WIDTH;
    }
    style
}

fn composer_line_input_style(status: text_input::Status) -> text_input::Style {
    match status {
        text_input::Status::Focused { .. } => input_style(status),
        text_input::Status::Hovered => input_style(text_input::Status::Active),
        text_input::Status::Active | text_input::Status::Disabled => {
            let mut style = input_style(status);
            style.background = Background::Color(Color::TRANSPARENT);
            style.border = Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_NONE.into(),
            };
            style
        }
    }
}

fn composer_body_style(_theme: &iced::Theme, status: text_editor::Status) -> text_editor::Style {
    let (background, border_color, border_width) = match status {
        text_editor::Status::Focused { .. } => (
            tokens::SURFACE_PURE,
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
        ),
        text_editor::Status::Hovered => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_editor::Status::Active => (
            tokens::CANVAS,
            Color::TRANSPARENT,
            0.0,
        ),
        text_editor::Status::Disabled => (
            tokens::SURFACE_WELL,
            tokens::BORDER_HAIRLINE,
            tokens::HAIRLINE_WIDTH,
        ),
    };

    text_editor::Style {
        background: Background::Color(background),
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        placeholder: tokens::INK_MUTED,
        value: tokens::INK_PRIMARY,
        selection: tokens::PRIMARY_SOFT,
    }
}

fn send_pill_style(disabled: bool, status: button::Status) -> button::Style {
    if disabled {
        return button::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            text_color: tokens::INK_MUTED,
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        };
    }
    crate::app::widgets::primary_pill_style(status)
}


