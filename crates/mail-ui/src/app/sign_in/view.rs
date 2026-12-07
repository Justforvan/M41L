//! Sign In and Edit Account Light Calm view builders.

use iced::widget::{
    Svg, button, column, container, row, scrollable, space, svg, text, text_input, tooltip,
};
use iced::{Alignment, Element, Fill, Length, Padding};
use mail_core::credentials::SecretString;
use mail_core::presets::{ALL_PROVIDERS, preset_for};

use crate::app::focus::{
    SIGN_IN_EMAIL_ID, SIGN_IN_FROM_ID, SIGN_IN_IMAP_HOST_ID, SIGN_IN_IMAP_PORT_ID,
    SIGN_IN_IMAP_USER_ID, SIGN_IN_NAME_ID, SIGN_IN_PASSWORD_ID, SIGN_IN_SMTP_HOST_ID,
    SIGN_IN_SMTP_PORT_ID, SIGN_IN_SMTP_USER_ID, SignInFocus, SurfaceFocus,
};
use crate::app::widgets::{
    IconButtonStyle, disclosure_button_style, field_label, focus_ring, hairline_rule, input_style,
    preset_button_style, primary_pill_style, quiet_scrollbar_style, quiet_vertical_scrollbar,
    secondary_button_style, tls_mode_row, tooltip_icon_button, view_loading_status,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

impl AppState {
    fn sign_in_focused(&self, target: &SignInFocus) -> bool {
        self.surface_focus.as_ref() == Some(&SurfaceFocus::SignIn(target.clone()))
    }

    pub(in crate::app) fn view_sign_in(&self) -> Element<'_, Message> {
        let has_accounts = !self.snapshot.accounts.is_empty();
        let is_edit = self.sign_in.is_edit();
        let icon_btn_size = tokens::icon_button_size(self.window_width);

        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_AUTH_WIDTH)
            .height(tokens::LOGO_AUTH_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let mut top_row = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        if has_accounts {
            let back_btn = tooltip_icon_button(
                icons::IconKind::Back,
                icons::ICON_SIZE,
                icon_btn_size,
                "Back",
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.sign_in_focused(&SignInFocus::Back),
                },
                (!self.sign_in.connecting).then_some(Message::CancelSignIn),
                tooltip::Position::Bottom,
            );
            top_row = top_row.push(back_btn);
        }
        top_row = top_row.push(logo);

        let heading = if is_edit {
            "Edit account"
        } else if has_accounts {
            "Add account"
        } else {
            "Sign in"
        };

        let mut preset_row = row![].spacing(tokens::SPACE_2).width(Fill);
        for kind in ALL_PROVIDERS {
            let preset = preset_for(kind);
            let selected = self.sign_in.provider == kind;
            let focused = self.sign_in_focused(&SignInFocus::Preset(kind));
            let btn = button(
                container(
                    text(preset.label)
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font),
                )
                .width(Fill)
                .center_x(Fill),
            )
            .width(Fill)
            .height(tokens::tap_height(self.window_width))
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_2,
                right: tokens::SPACE_2,
            })
            .style(move |_theme, status| preset_button_style(selected, focused, status))
            .on_press_maybe((!self.sign_in.connecting).then_some(Message::SelectPreset(kind)));
            preset_row = preset_row.push(btn);
        }

        let mut stack = column![
            top_row,
            text(heading)
                .size(tokens::HEADLINE_MD.size)
                .line_height(tokens::HEADLINE_MD.line_height)
                .font(tokens::HEADLINE_MD.font)
                .color(tokens::INK_PRIMARY),
            preset_row,
        ]
        .spacing(tokens::SPACE_4)
        .width(Fill)
        .max_width(tokens::CANVAS_MAX_AUTH);

        if let Some(hint) = self.sign_in.active_hint() {
            stack = stack.push(
                text(hint)
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_SECONDARY),
            );
        }

        if let Some(banner) = self.view_error_banner() {
            stack = stack.push(banner);
        }

        let password_placeholder = if is_edit { "Unchanged" } else { "" };

        stack = stack
            .push(self.labeled_input(
                "Email",
                &self.sign_in.email,
                self.sign_in.email_placeholder(),
                false,
                false,
                SIGN_IN_EMAIL_ID,
                self.sign_in_focused(&SignInFocus::Email),
                Message::EmailChanged,
            ))
            .push(self.labeled_input(
                "Password",
                self.sign_in.password.expose_secret(),
                password_placeholder,
                true,
                false,
                SIGN_IN_PASSWORD_ID,
                self.sign_in_focused(&SignInFocus::Password),
                |raw| Message::PasswordChanged(SecretString::new(raw)),
            ))
            .push(self.labeled_input(
                "Name",
                &self.sign_in.display_name,
                "",
                false,
                false,
                SIGN_IN_NAME_ID,
                self.sign_in_focused(&SignInFocus::DisplayName),
                Message::DisplayNameChanged,
            ));

        if !is_edit {
            stack = stack.push(self.labeled_input(
                "From",
                &self.sign_in.from_email,
                "hello@domain.example",
                false,
                false,
                SIGN_IN_FROM_ID,
                self.sign_in_focused(&SignInFocus::FromEmail),
                Message::FromEmailChanged,
            ));
        }

        let servers_toggle = button(
            row![
                text("Servers")
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_SECONDARY),
                space().width(Fill),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE_SM,
                    tokens::INK_SECONDARY,
                ),
            ]
            .align_y(Alignment::Center)
            .width(Fill),
        )
        .width(Fill)
        .height(tokens::tap_height(self.window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_1,
            right: tokens::SPACE_1,
        })
        .style(move |_theme, status| {
            let mut style = disclosure_button_style(status);
            if self.sign_in_focused(&SignInFocus::ServersToggle) {
                style.border.color = tokens::PRIMARY;
                style.border.width = tokens::FOCUS_RING_WIDTH;
            }
            style
        })
        .on_press_maybe((!self.sign_in.connecting).then_some(Message::ToggleServers));

        stack = stack.push(hairline_rule()).push(servers_toggle);

        if self.sign_in.servers_expanded {
            stack = stack.push(self.view_servers_panel());
        }

        if self.sign_in.connecting {
            stack = stack.push(view_loading_status("Verifying IMAP & SMTP connection..."));
        }

        let primary_label = match (is_edit, self.sign_in.connecting) {
            (true, true) => "Saving...",
            (true, false) => "Save",
            (false, true) => "Connecting...",
            (false, false) => "Connect",
        };
        let primary_btn = button(
            container(
                text(primary_label)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font),
            )
            .width(Fill)
            .center_x(Fill)
            .center_y(Fill),
        )
        .width(Fill)
        .height(tokens::MIN_TAP_TARGET)
        .padding(Padding {
            top: tokens::SPACE_3,
            bottom: tokens::SPACE_3,
            left: tokens::SPACE_6,
            right: tokens::SPACE_6,
        })
        .style(|_theme, status| primary_pill_style(status))
        .on_press_maybe((!self.sign_in.connecting).then_some(Message::ConnectSubmitted));
        // A PRIMARY border on the PRIMARY fill is invisible; the ring belongs outside the pill.
        let primary_btn = focus_ring(primary_btn, self.sign_in_focused(&SignInFocus::Connect));

        if has_accounts {
            let cancel_btn = button(
                container(
                    text("Cancel")
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font),
                )
                .center_x(Fill)
                .center_y(Fill),
            )
            .height(tokens::MIN_TAP_TARGET)
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: tokens::SPACE_6,
                right: tokens::SPACE_6,
            })
            .style(move |_theme, status| {
                let mut style = secondary_button_style(status);
                if self.sign_in_focused(&SignInFocus::Cancel) {
                    style.border.color = tokens::PRIMARY;
                    style.border.width = tokens::FOCUS_RING_WIDTH;
                }
                style
            })
            .on_press_maybe((!self.sign_in.connecting).then_some(Message::CancelSignIn));

            stack = stack.push(
                row![cancel_btn, primary_btn]
                    .spacing(tokens::SPACE_3)
                    .align_y(Alignment::Center)
                    .width(Fill),
            );
        } else {
            stack = stack.push(primary_btn);
        }

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let centered = container(stack)
            .width(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x + tokens::SPACE_3,
            })
            .center_x(Fill);

        scrollable(centered)
            .width(Fill)
            .height(Fill)
            .direction(quiet_vertical_scrollbar())
            .style(|_theme, status| quiet_scrollbar_style(status))
            .into()
    }

    fn view_servers_panel(&self) -> Element<'_, Message> {
        let imap_row = row![
            column![
                field_label("Host"),
                self.labeled_text_input(
                    &self.sign_in.imap_host,
                    "imap.example.com",
                    false,
                    true,
                    SIGN_IN_IMAP_HOST_ID,
                    self.sign_in_focused(&SignInFocus::ImapHost),
                    Length::Fill,
                    Message::ImapHostChanged,
                ),
            ]
            .spacing(tokens::SPACE_1)
            .width(Fill),
            column![
                field_label("Port"),
                self.labeled_text_input(
                    &self.sign_in.imap_port,
                    "993",
                    false,
                    true,
                    SIGN_IN_IMAP_PORT_ID,
                    self.sign_in_focused(&SignInFocus::ImapPort),
                    Length::Fixed(tokens::PORT_INPUT_WIDTH),
                    Message::ImapPortChanged,
                ),
            ]
            .spacing(tokens::SPACE_1),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        let imap_tls = tls_mode_row(
            self.sign_in.imap_tls_mode,
            self.sign_in.connecting,
            self.window_width,
            self.surface_focus.as_ref().and_then(|focus| match focus {
                SurfaceFocus::SignIn(SignInFocus::ImapTls(mode)) => Some(*mode),
                _ => None,
            }),
            Message::ImapTlsModeSelected,
        );

        let smtp_row = row![
            column![
                field_label("Host"),
                self.labeled_text_input(
                    &self.sign_in.smtp_host,
                    "smtp.example.com",
                    false,
                    true,
                    SIGN_IN_SMTP_HOST_ID,
                    self.sign_in_focused(&SignInFocus::SmtpHost),
                    Length::Fill,
                    Message::SmtpHostChanged,
                ),
            ]
            .spacing(tokens::SPACE_1)
            .width(Fill),
            column![
                field_label("Port"),
                self.labeled_text_input(
                    &self.sign_in.smtp_port,
                    "587",
                    false,
                    true,
                    SIGN_IN_SMTP_PORT_ID,
                    self.sign_in_focused(&SignInFocus::SmtpPort),
                    Length::Fixed(tokens::PORT_INPUT_WIDTH),
                    Message::SmtpPortChanged,
                ),
            ]
            .spacing(tokens::SPACE_1),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        let smtp_tls = tls_mode_row(
            self.sign_in.smtp_tls_mode,
            self.sign_in.connecting,
            self.window_width,
            self.surface_focus.as_ref().and_then(|focus| match focus {
                SurfaceFocus::SignIn(SignInFocus::SmtpTls(mode)) => Some(*mode),
                _ => None,
            }),
            Message::SmtpTlsModeSelected,
        );

        column![
            text("IMAP")
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_MUTED),
            imap_row,
            imap_tls,
            self.labeled_input(
                "Username",
                &self.sign_in.imap_username,
                "",
                false,
                false,
                SIGN_IN_IMAP_USER_ID,
                self.sign_in_focused(&SignInFocus::ImapUsername),
                Message::ImapUsernameChanged,
            ),
            hairline_rule(),
            text("SMTP")
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_MUTED),
            smtp_row,
            smtp_tls,
            self.labeled_input(
                "Username",
                &self.sign_in.smtp_username,
                "",
                false,
                false,
                SIGN_IN_SMTP_USER_ID,
                self.sign_in_focused(&SignInFocus::SmtpUsername),
                Message::SmtpUsernameChanged,
            ),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill)
        .into()
    }

    #[allow(clippy::too_many_arguments)]
    fn labeled_input<'a>(
        &self,
        label: &'static str,
        value: &str,
        placeholder: &str,
        secure: bool,
        mono: bool,
        id: &'static str,
        focused: bool,
        on_input: impl Fn(String) -> Message + 'a,
    ) -> Element<'a, Message> {
        column![
            field_label(label),
            self.labeled_text_input(
                value,
                placeholder,
                secure,
                mono,
                id,
                focused,
                Length::Fill,
                on_input
            ),
        ]
        .spacing(tokens::SPACE_1)
        .width(Fill)
        .into()
    }

    #[allow(clippy::too_many_arguments)]
    fn labeled_text_input<'a>(
        &self,
        value: &str,
        placeholder: &str,
        secure: bool,
        mono: bool,
        id: &'static str,
        focused: bool,
        width: Length,
        on_input: impl Fn(String) -> Message + 'a,
    ) -> Element<'a, Message> {
        focus_ring(
            self.styled_text_input(value, placeholder, secure, mono, id, width, on_input),
            focused,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn styled_text_input<'a>(
        &self,
        value: &str,
        placeholder: &str,
        secure: bool,
        mono: bool,
        id: &'static str,
        width: Length,
        on_input: impl Fn(String) -> Message + 'a,
    ) -> text_input::TextInput<'a, Message> {
        let scale = if mono { tokens::MONO_SM } else { tokens::BODY_MD };
        let vertical = tokens::tap_padding(
            self.window_width,
            tokens::SPACE_2,
            scale.line_height.0,
        );
        let input = text_input(placeholder, value)
            .id(iced::widget::Id::new(id))
            .font(scale.font)
            .size(scale.size)
            .width(width)
            .padding(Padding {
                top: vertical,
                bottom: vertical,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .secure(secure)
            .style(|_theme, status| input_style(status));

        if self.sign_in.connecting {
            input
        } else {
            input.on_input(on_input)
        }
    }
}
