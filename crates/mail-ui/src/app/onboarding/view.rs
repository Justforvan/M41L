//! Onboarding Light Calm views: five steps, the Custom sub-state, and the help modal.

use iced::widget::{
    Svg, button, center, column, container, mouse_area, opaque, row, scrollable, space, svg, text,
    text_input, tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding};
use mail_core::domain::TlsMode;
use mail_core::service::SetupProtocol;

use super::a11y::control_names;
use super::copy;
use super::failure::{SetupCause, SetupField};
use super::session::{
    ConnectionPhase, CopyState, HelpMode, HelpState, OnboardingSession, ProtocolState,
    ProviderView, Step,
};
use crate::app::focus::{
    ONBOARDING_EMAIL_ID, ONBOARDING_IMAP_HOST_ID, ONBOARDING_IMAP_PASSWORD_ID,
    ONBOARDING_IMAP_PORT_ID, ONBOARDING_IMAP_USER_ID, ONBOARDING_PASSWORD_ID,
    ONBOARDING_SMTP_HOST_ID, ONBOARDING_SMTP_PASSWORD_ID, ONBOARDING_SMTP_PORT_ID,
    ONBOARDING_SMTP_USER_ID, OnboardingFocus, SurfaceFocus,
};
use crate::app::widgets::{
    IconButtonStyle, disclosure_button_style, field_label, focus_ring, hairline_rule,
    icon_tooltip_style, modal_cancel_button_style, preset_button_style, primary_pill_style,
    quiet_scrollbar_style, quiet_vertical_scrollbar, tooltip_icon_button,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

/// Optional trailing tools inside an icon field.
#[allow(clippy::large_enum_variant)]
enum Trailing {
    None,
    Alert,
    Eye {
        visible: bool,
        label: &'static str,
        focused: bool,
        on_press: Message,
    },
    HelpAndEye {
        help: Message,
        visible: bool,
        eye_label: &'static str,
        eye_focused: bool,
        eye: Message,
    },
}

impl AppState {
    fn onboarding_focused(&self, target: &OnboardingFocus) -> bool {
        self.surface_focus.as_ref() == Some(&SurfaceFocus::Onboarding(target.clone()))
    }

    pub(in crate::app) fn view_onboarding(&self) -> Element<'_, Message> {
        let Some(session) = self.onboarding.as_ref() else {
            return space().into();
        };
        let gutter_x = tokens::fluid_gutter_x(self.window_width);

        let header = row![
            self.view_onboarding_header(session),
            space().width(Fill),
            text(format!("{}/{}", session.step_index(), session.total()))
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED),
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        let canvas = container(
            column![header, self.view_onboarding_progress(session)]
                .spacing(tokens::SPACE_3)
                .width(Fill),
        )
        .width(Fill)
        .max_width(tokens::CANVAS_MAX_AUTH);

        let body = container(self.view_onboarding_body(session))
            .width(Fill)
            .max_width(tokens::CANVAS_MAX_AUTH)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x + tokens::SPACE_3,
            })
            .center_x(Fill);

        let footer = container(self.view_onboarding_footer(session))
            .width(Fill)
            .max_width(tokens::CANVAS_MAX_AUTH)
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x,
            })
            .center_x(Fill);

        column![
            container(canvas)
                .width(Fill)
                .padding(Padding {
                    top: tokens::CANVAS_GUTTER_TOP,
                    bottom: tokens::SPACE_3,
                    left: gutter_x,
                    right: gutter_x,
                })
                .center_x(Fill),
            scrollable(body)
                .width(Fill)
                .height(Fill)
                .direction(quiet_vertical_scrollbar())
                .style(|_theme, status| quiet_scrollbar_style(status)),
            footer,
        ]
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn view_onboarding_header<'a>(
        &'a self,
        session: &'a OnboardingSession,
    ) -> Element<'a, Message> {
        let mut header: Vec<Element<'a, Message>> = Vec::new();
        if session.back_available() {
            header.push(tooltip_icon_button(
                icons::IconKind::Back,
                icons::ICON_SIZE,
                tokens::icon_button_size(self.window_width),
                control_names().back,
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.onboarding_focused(&OnboardingFocus::Back),
                },
                Some(Message::OnboardingBack),
                tooltip::Position::Bottom,
            ));
        }
        if session.step == Step::Done {
            header.push(
                Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
                    .width(tokens::LOGO_AUTH_WIDTH)
                    .height(tokens::LOGO_AUTH_HEIGHT)
                    .style(|_theme, _status| svg::Style {
                        color: Some(tokens::PRIMARY),
                    })
                    .into(),
            );
        }
        let mut line = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        for item in header {
            line = line.push(item);
        }
        line.into()
    }

    fn view_onboarding_progress<'a>(
        &'a self,
        session: &'a OnboardingSession,
    ) -> Element<'a, Message> {
        let progress = session.progress();
        let mut segments = row![].spacing(tokens::SPACE_1).width(Fill);
        for index in 0..progress.segments {
            let filled = index < progress.filled;
            segments = segments.push(container(space()).width(Fill).height(3.0).style(
                move |_theme| container::Style {
                    background: Some(Background::Color(if filled {
                        tokens::PRIMARY
                    } else {
                        tokens::SURFACE_WELL
                    })),
                    border: Border {
                        color: Color::TRANSPARENT,
                        width: 0.0,
                        radius: tokens::RADIUS_FULL.into(),
                    },
                    ..container::Style::default()
                },
            ));
        }
        segments.into()
    }

    fn view_onboarding_body<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        match session.step {
            Step::Welcome => self.view_welcome(),
            Step::Provider => self.view_provider(session),
            Step::Email => self.view_email(session),
            Step::Connection => self.view_connection(session),
            Step::Done => self.view_done(session),
        }
    }

    fn heading<'a>(&'a self, label: &'static str) -> Element<'a, Message> {
        text(label)
            .size(tokens::HEADLINE_LG.size)
            .line_height(tokens::HEADLINE_LG.line_height)
            .font(tokens::HEADLINE_LG.font)
            .color(tokens::INK_PRIMARY)
            .into()
    }

    fn view_welcome(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(78.0)
            .height(84.0)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });
        let envelope = icons::icon(icons::IconKind::Envelope, 48.0, tokens::INK_MUTED);
        let heading = tooltip(
            text(copy::WELCOME_HEADING)
                .size(tokens::DISPLAY_LG.size)
                .line_height(tokens::DISPLAY_LG.line_height)
                .font(tokens::DISPLAY_LG.font)
                .color(tokens::INK_PRIMARY),
            body_text(copy::WELCOME_DESCRIPTION),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());
        column![
            container(logo).width(Fill).center_x(Fill),
            container(envelope).width(Fill).center_x(Fill),
            heading,
        ]
        .spacing(tokens::SPACE_6)
        .width(Fill)
        .align_x(Alignment::Center)
        .into()
    }

    fn view_provider<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let heading = row![
            self.heading(session.heading()),
            space().width(Fill),
            tooltip_icon_button(
                icons::IconKind::Help,
                icons::ICON_SIZE,
                tokens::icon_button_size(self.window_width),
                control_names().provider_help,
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.onboarding_focused(&OnboardingFocus::ProviderHelp),
                },
                Some(Message::OnboardingOpenHelp(
                    super::HelpTrigger::ProviderHelp
                )),
                tooltip::Position::Bottom,
            ),
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        let body: Element<'_, Message> = match session.provider_view {
            ProviderView::Tiles => self.view_provider_tiles(session),
            ProviderView::CustomServers => self.view_custom_servers(session),
        };

        column![heading, body]
            .spacing(tokens::SPACE_6)
            .width(Fill)
            .into()
    }

    fn view_provider_tiles<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let mut rows = column![].spacing(tokens::SPACE_2).width(Fill);
        for pair in mail_core::presets::ALL_PROVIDERS.chunks(2) {
            let mut grid_row = row![].spacing(tokens::SPACE_2).width(Fill);
            for kind in pair {
                let kind = *kind;
                let selected = session.provider == kind;
                let focused = self.onboarding_focused(&OnboardingFocus::ProviderTile(kind));
                let check = if selected {
                    icons::icon(icons::IconKind::Check, 16.0, tokens::PRIMARY_STRONG)
                } else {
                    icons::icon(icons::IconKind::Check, 16.0, Color::TRANSPARENT)
                };
                let tile = button(
                    container(
                        column![
                            row![space().width(Fill), check]
                                .width(Fill)
                                .align_y(Alignment::Center),
                            text(copy::provider_label(kind))
                                .size(tokens::HEADLINE_SM.size)
                                .line_height(tokens::HEADLINE_SM.line_height)
                                .font(tokens::HEADLINE_SM.font)
                                .color(tokens::INK_PRIMARY),
                        ]
                        .spacing(tokens::SPACE_2)
                        .width(Fill),
                    )
                    .width(Fill)
                    .padding(tokens::SPACE_4),
                )
                .width(Fill)
                .height(Length::Fixed(92.0))
                .style(move |_theme, status| preset_button_style(selected, focused, status))
                .on_press(Message::OnboardingProviderSelected(kind));
                grid_row = grid_row.push(
                    tooltip(
                        tile,
                        body_text(copy::provider_hint(kind)),
                        tooltip::Position::Bottom,
                    )
                    .style(|_theme| icon_tooltip_style()),
                );
            }
            rows = rows.push(grid_row);
        }
        rows.into()
    }

    fn view_custom_servers<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let grid_button = tooltip_icon_button(
            icons::IconKind::Grid,
            icons::ICON_SIZE,
            tokens::icon_button_size(self.window_width),
            control_names().back_to_providers,
            IconButtonStyle::Normal {
                active: false,
                focused: self.onboarding_focused(&OnboardingFocus::ShowTiles),
            },
            Some(Message::OnboardingShowProviderTiles),
            tooltip::Position::Bottom,
        );

        let hosts = row![
            described(
                self.icon_field(
                    icons::IconKind::Server,
                    session.imap_host_placeholder(),
                    &session.custom.imap_host,
                    false,
                    ONBOARDING_IMAP_HOST_ID,
                    self.onboarding_focused(&OnboardingFocus::ImapHost),
                    session.field_errors.get(SetupField::ImapHost).is_some(),
                    |value| Message::OnboardingCustomHostChanged(SetupProtocol::Imap, value),
                    Trailing::None,
                ),
                copy::IMAP_HOST,
                None,
            ),
            described(
                self.icon_field(
                    icons::IconKind::Server,
                    session.smtp_host_placeholder(),
                    &session.custom.smtp_host,
                    false,
                    ONBOARDING_SMTP_HOST_ID,
                    self.onboarding_focused(&OnboardingFocus::SmtpHost),
                    session.field_errors.get(SetupField::SmtpHost).is_some(),
                    |value| Message::OnboardingCustomHostChanged(SetupProtocol::Smtp, value),
                    Trailing::None,
                ),
                copy::SMTP_HOST,
                None,
            ),
        ]
        .spacing(tokens::SPACE_4)
        .width(Fill);

        let advanced = tooltip_icon_button(
            icons::IconKind::ChevronDown,
            icons::ICON_SIZE_SM,
            38.0,
            control_names().advanced,
            IconButtonStyle::Normal {
                active: session.custom.advanced_open,
                focused: self.onboarding_focused(&OnboardingFocus::AdvancedToggle),
            },
            Some(Message::OnboardingToggleAdvanced),
            tooltip::Position::Top,
        );

        let mut stack = column![
            row![grid_button, space().width(Fill), advanced]
                .spacing(tokens::SPACE_2)
                .align_y(Alignment::Center),
            hosts,
        ]
        .spacing(tokens::SPACE_4)
        .width(Fill);
        if session.custom.advanced_open {
            stack = stack.push(self.view_advanced_panel(session));
        }
        stack.into()
    }

    fn view_advanced_panel<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let imap_port = described(
            self.icon_field(
                icons::IconKind::Server,
                "",
                &session.custom.imap_port,
                false,
                ONBOARDING_IMAP_PORT_ID,
                self.onboarding_focused(&OnboardingFocus::ImapPort),
                session.field_errors.get(SetupField::ImapPort).is_some(),
                |value| Message::OnboardingCustomPortChanged(SetupProtocol::Imap, value),
                Trailing::None,
            ),
            copy::IMAP_PORT,
            None,
        );
        let smtp_port = described(
            self.icon_field(
                icons::IconKind::Server,
                "",
                &session.custom.smtp_port,
                false,
                ONBOARDING_SMTP_PORT_ID,
                self.onboarding_focused(&OnboardingFocus::SmtpPort),
                session.field_errors.get(SetupField::SmtpPort).is_some(),
                |value| Message::OnboardingCustomPortChanged(SetupProtocol::Smtp, value),
                Trailing::None,
            ),
            copy::SMTP_PORT,
            None,
        );

        let imap_user = described(
            self.icon_field(
                icons::IconKind::AtSign,
                copy::USERNAME,
                &session.custom.imap_username_override,
                false,
                ONBOARDING_IMAP_USER_ID,
                self.onboarding_focused(&OnboardingFocus::ImapUsername),
                session.field_errors.get(SetupField::ImapUsername).is_some(),
                |value| Message::OnboardingCustomUsernameChanged(SetupProtocol::Imap, value),
                Trailing::None,
            ),
            copy::IMAP_USERNAME,
            None,
        );
        let smtp_user = described(
            self.icon_field(
                icons::IconKind::AtSign,
                copy::USERNAME,
                &session.custom.smtp_username_override,
                false,
                ONBOARDING_SMTP_USER_ID,
                self.onboarding_focused(&OnboardingFocus::SmtpUsername),
                session.field_errors.get(SetupField::SmtpUsername).is_some(),
                |value| Message::OnboardingCustomUsernameChanged(SetupProtocol::Smtp, value),
                Trailing::None,
            ),
            copy::SMTP_USERNAME,
            None,
        );

        let imap_password = described(
            self.icon_field(
                icons::IconKind::Key,
                copy::PASSWORD,
                session.custom.imap_password_override.expose_secret(),
                !session.custom.imap_password_visible,
                ONBOARDING_IMAP_PASSWORD_ID,
                self.onboarding_focused(&OnboardingFocus::ImapPassword),
                session.field_errors.get(SetupField::ImapPassword).is_some(),
                |value| {
                    Message::OnboardingCustomPasswordChanged(
                        SetupProtocol::Imap,
                        mail_core::credentials::SecretString::new(value),
                    )
                },
                Trailing::Eye {
                    visible: session.custom.imap_password_visible,
                    label: session.protocol_eye_name(SetupProtocol::Imap),
                    focused: self.onboarding_focused(&OnboardingFocus::ImapEye),
                    on_press: Message::OnboardingToggleProtocolPasswordVisibility(
                        SetupProtocol::Imap,
                    ),
                },
            ),
            copy::IMAP_PASSWORD,
            Some(copy::OPTIONAL_FALLBACK),
        );
        let smtp_password = described(
            self.icon_field(
                icons::IconKind::Key,
                copy::PASSWORD,
                session.custom.smtp_password_override.expose_secret(),
                !session.custom.smtp_password_visible,
                ONBOARDING_SMTP_PASSWORD_ID,
                self.onboarding_focused(&OnboardingFocus::SmtpPassword),
                session.field_errors.get(SetupField::SmtpPassword).is_some(),
                |value| {
                    Message::OnboardingCustomPasswordChanged(
                        SetupProtocol::Smtp,
                        mail_core::credentials::SecretString::new(value),
                    )
                },
                Trailing::Eye {
                    visible: session.custom.smtp_password_visible,
                    label: session.protocol_eye_name(SetupProtocol::Smtp),
                    focused: self.onboarding_focused(&OnboardingFocus::SmtpEye),
                    on_press: Message::OnboardingToggleProtocolPasswordVisibility(
                        SetupProtocol::Smtp,
                    ),
                },
            ),
            copy::SMTP_PASSWORD,
            Some(copy::OPTIONAL_FALLBACK),
        );

        column![
            hairline_rule(),
            layout_pair(column_label(copy::IMAP), column_label(copy::SMTP)),
            layout_pair(imap_port, smtp_port),
            layout_pair(
                self.tls_row(SetupProtocol::Imap, session.custom.imap_tls),
                self.tls_row(SetupProtocol::Smtp, session.custom.smtp_tls),
            ),
            layout_pair(imap_user, smtp_user),
            layout_pair(imap_password, smtp_password),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill)
        .into()
    }

    fn tls_row<'a>(&'a self, protocol: SetupProtocol, current: TlsMode) -> Element<'a, Message> {
        let (label, field) = match protocol {
            SetupProtocol::Imap => (copy::IMAP_SECURITY, SetupField::ImapTls),
            SetupProtocol::Smtp => (copy::SMTP_SECURITY, SetupField::SmtpTls),
        };
        let invalid = self
            .onboarding
            .as_ref()
            .is_some_and(|session| session.field_errors.get(field).is_some());
        let mut modes = row![].spacing(tokens::SPACE_2).width(Fill);
        for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
            let active = current == mode;
            let focused = self.onboarding_focused(&match protocol {
                SetupProtocol::Imap => OnboardingFocus::ImapTls(mode),
                SetupProtocol::Smtp => OnboardingFocus::SmtpTls(mode),
            });
            modes = modes.push(
                button(
                    container(
                        text(copy::tls_label(mode))
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font),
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
                .style(move |_theme, status| preset_button_style(active, focused, status))
                .on_press(Message::OnboardingCustomTlsSelected(protocol, mode)),
            );
        }
        container(
            column![field_label(label), modes]
                .spacing(tokens::SPACE_1)
                .width(Fill),
        )
        .width(Fill)
        .padding(tokens::SPACE_1)
        .style(move |_theme| container::Style {
            border: Border {
                color: if invalid {
                    tokens::DANGER
                } else {
                    Color::TRANSPARENT
                },
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_SM.into(),
            },
            ..container::Style::default()
        })
        .into()
    }

    fn view_email<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let kicker = tooltip(
            text(copy::provider_label(session.provider))
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::INK_SECONDARY),
            body_text(copy::provider_sentence(session.provider)),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());

        let email_field = tooltip(
            self.icon_field(
                icons::IconKind::AtSign,
                copy::EMAIL_HEADING,
                &session.email,
                false,
                ONBOARDING_EMAIL_ID,
                self.onboarding_focused(&OnboardingFocus::Email),
                session.field_errors.get(SetupField::Email).is_some(),
                Message::OnboardingEmailChanged,
                Trailing::Alert,
            ),
            body_text(session.email_example()),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());

        let password_field = self.icon_field(
            icons::IconKind::Key,
            copy::password_name(session.provider),
            session.password.expose_secret(),
            !session.password_visible,
            ONBOARDING_PASSWORD_ID,
            self.onboarding_focused(&OnboardingFocus::Password),
            session.field_errors.get(SetupField::Password).is_some(),
            |value| {
                Message::OnboardingPasswordChanged(mail_core::credentials::SecretString::new(value))
            },
            Trailing::HelpAndEye {
                help: Message::OnboardingOpenHelp(super::HelpTrigger::PasswordHelp),
                visible: session.password_visible,
                eye_label: session.primary_eye_name(),
                eye_focused: self.onboarding_focused(&OnboardingFocus::PasswordEye),
                eye: Message::OnboardingTogglePasswordVisibility,
            },
        );
        let password_field: Element<'_, Message> = match session.password_description() {
            Some(description) => tooltip(
                password_field,
                body_text(description),
                tooltip::Position::Top,
            )
            .style(|_theme| icon_tooltip_style())
            .into(),
            None => password_field,
        };

        let mut stack = column![kicker, email_field]
            .spacing(tokens::SPACE_4)
            .width(Fill);
        if let Some(hint) = session.mismatch_hint() {
            let focused = self.onboarding_focused(&OnboardingFocus::MismatchChip(hint));
            let chip = tooltip(
                button(
                    row![
                        icons::icon(
                            icons::IconKind::Swap,
                            icons::ICON_SIZE_SM,
                            tokens::PRIMARY_STRONG
                        ),
                        text(copy::provider_label(hint))
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::PRIMARY_STRONG),
                    ]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
                )
                .padding(Padding {
                    top: tokens::SPACE_1,
                    bottom: tokens::SPACE_1,
                    left: tokens::SPACE_2,
                    right: tokens::SPACE_3,
                })
                .style(move |_theme, status| {
                    let mut style = disclosure_button_style(status);
                    style.border.color = tokens::BORDER_HAIRLINE;
                    style.border.width = tokens::HAIRLINE_WIDTH;
                    if focused {
                        style.border.color = tokens::PRIMARY;
                        style.border.width = tokens::FOCUS_RING_WIDTH;
                    }
                    style
                })
                .on_press(Message::OnboardingMismatchChipPressed),
                body_text(copy::mismatch_sentence(hint)),
                tooltip::Position::Bottom,
            )
            .style(|_theme| icon_tooltip_style());
            stack = stack.push(container(chip).width(Fill));
        }
        stack = stack.push(password_field);
        stack.into()
    }

    fn view_connection<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        let lock = tooltip(
            icons::icon(
                icons::IconKind::Lock,
                icons::ICON_SIZE_SM,
                tokens::INK_MUTED,
            ),
            body_text(copy::ENCRYPTED_DESCRIPTION),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());

        let heading = row![lock, self.heading(copy::CONNECTION_HEADING)]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center);

        let request = session.prepared_request.as_ref();
        let imap_host = request
            .map(|req| req.imap_host.trim().to_owned())
            .unwrap_or_default();
        let smtp_host = request
            .map(|req| req.smtp_host.trim().to_owned())
            .unwrap_or_default();

        focus_ring(
            column![
                heading,
                self.view_status_row(SetupProtocol::Imap, &imap_host, session),
                hairline_rule(),
                self.view_status_row(SetupProtocol::Smtp, &smtp_host, session),
            ]
            .spacing(tokens::SPACE_4)
            .width(Fill),
            self.onboarding_focused(&OnboardingFocus::StatusRegion),
        )
    }

    fn view_status_row<'a>(
        &'a self,
        protocol: SetupProtocol,
        host: &str,
        session: &'a OnboardingSession,
    ) -> Element<'a, Message> {
        let (label, state) = match protocol {
            SetupProtocol::Imap => (copy::IMAP, session.imap),
            SetupProtocol::Smtp => (copy::SMTP, session.smtp),
        };
        let (glyph, ink, word) = match state {
            ProtocolState::Checking => (icons::IconKind::Sync, tokens::INK_MUTED, copy::CHECKING),
            ProtocolState::Verified => (icons::IconKind::Check, tokens::PRIMARY, copy::VERIFIED),
            ProtocolState::Failed(_) => (icons::IconKind::Alert, tokens::DANGER, copy::FAILED),
        };
        let protocol_icon = match protocol {
            SetupProtocol::Imap => icons::IconKind::Server,
            SetupProtocol::Smtp => icons::IconKind::Send,
        };

        let mut cluster = row![
            icons::icon(glyph, icons::ICON_SIZE_SM, ink),
            text(word)
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(ink),
        ]
        .spacing(tokens::SPACE_1)
        .align_y(Alignment::Center);

        if let ProtocolState::Failed(cause) = state {
            cluster = cluster.push(
                text(cause.word())
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font)
                    .color(tokens::DANGER),
            );
        }
        if session.row_help_available(protocol) {
            cluster = cluster.push(tooltip_icon_button(
                icons::IconKind::Help,
                icons::ICON_SIZE_SM,
                32.0,
                session.row_help_name(protocol),
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.onboarding_focused(&OnboardingFocus::RowHelp(protocol)),
                },
                Some(Message::OnboardingOpenHelp(super::HelpTrigger::RowHelp(
                    protocol,
                ))),
                tooltip::Position::Top,
            ));
        }

        row![
            icons::icon(protocol_icon, icons::ICON_SIZE_SM, tokens::INK_MUTED),
            text(label)
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::INK_PRIMARY),
            text(host.to_owned())
                .size(tokens::MONO_SM.size)
                .line_height(tokens::MONO_SM.line_height)
                .font(tokens::MONO_SM.font)
                .color(tokens::INK_MUTED),
            space().width(Fill),
            cluster,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill)
        .into()
    }

    fn view_done<'a>(&'a self, session: &'a OnboardingSession) -> Element<'a, Message> {
        // The connected address is the typed login email, even when a Custom SMTP username differs.
        let email = session.done_address().to_owned();
        let check = icons::icon(icons::IconKind::Check, 48.0, tokens::PRIMARY);
        let heading = tooltip(
            self.heading(copy::DONE_HEADING),
            body_text(copy::DONE_DESCRIPTION),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());
        let address = tooltip(
            text(email.clone())
                .size(tokens::MONO_SM.size)
                .line_height(tokens::MONO_SM.line_height)
                .font(tokens::MONO_SM.font)
                .color(tokens::INK_MUTED),
            body_text(copy::connected_account(&email)),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());
        column![
            container(check).width(Fill).center_x(Fill),
            heading,
            address,
        ]
        .spacing(tokens::SPACE_4)
        .width(Fill)
        .align_x(Alignment::Start)
        .into()
    }

    fn view_onboarding_footer<'a>(
        &'a self,
        session: &'a OnboardingSession,
    ) -> Element<'a, Message> {
        let mut footer = column![].spacing(tokens::SPACE_3).width(Fill);

        if session.save_failure.is_some() {
            let save_help = tooltip_icon_button(
                icons::IconKind::Help,
                icons::ICON_SIZE_SM,
                32.0,
                control_names().save_help,
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.onboarding_focused(&OnboardingFocus::SaveHelp),
                },
                Some(Message::OnboardingOpenHelp(super::HelpTrigger::SaveHelp)),
                tooltip::Position::Top,
            );
            footer = footer.push(
                container(
                    row![
                        icons::icon(icons::IconKind::Alert, icons::ICON_SIZE_SM, tokens::DANGER),
                        text(SetupCause::Save.word())
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::DANGER),
                        save_help,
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
                .style(|_theme| container::Style {
                    background: Some(Background::Color(tokens::DANGER_SOFT)),
                    border: Border {
                        color: tokens::DANGER,
                        width: tokens::HAIRLINE_WIDTH,
                        radius: tokens::RADIUS_XS.into(),
                    },
                    ..container::Style::default()
                }),
            );
        }

        let edit_details = session.phase == ConnectionPhase::Failed
            && session
                .failures
                .first()
                .is_some_and(|failure| failure.action.edit.is_some());
        let mut actions = row![].spacing(tokens::SPACE_3).align_y(Alignment::Center);
        if edit_details {
            let focused = self.onboarding_focused(&OnboardingFocus::EditDetails);
            actions = actions.push(
                button(
                    text(copy::EDIT_DETAILS)
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_SECONDARY),
                )
                .height(tokens::tap_height(self.window_width))
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_2,
                    right: tokens::SPACE_2,
                })
                .style(move |_theme, status| {
                    let mut style = disclosure_button_style(status);
                    if focused {
                        style.border.color = tokens::PRIMARY;
                        style.border.width = tokens::FOCUS_RING_WIDTH;
                    }
                    style
                })
                .on_press(Message::OnboardingEditDetails),
            );
        }
        actions = actions.push(space().width(Fill));
        actions = actions.push(self.view_onboarding_primary(session));

        footer.push(actions).into()
    }

    fn view_onboarding_primary<'a>(
        &'a self,
        session: &'a OnboardingSession,
    ) -> Element<'a, Message> {
        let busy = session.primary_busy();
        let enabled = session.primary_enabled();
        let focused = self.onboarding_focused(&OnboardingFocus::Primary);
        let ink = if busy {
            tokens::INK_SECONDARY
        } else {
            tokens::ON_PRIMARY
        };
        let glyph = match session.step {
            Step::Done => Some(icons::IconKind::Inbox),
            Step::Welcome | Step::Provider | Step::Email => Some(icons::IconKind::ArrowRight),
            Step::Connection => None,
        };
        let mut label = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        if let Some(glyph) = glyph {
            label = label.push(icons::icon(glyph, icons::ICON_SIZE_SM, ink));
        }
        label = label.push(
            text(session.primary_label())
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(ink),
        );

        let pill = button(container(label).width(Fill).center_x(Fill).center_y(Fill))
            .width(Fill)
            .height(tokens::MIN_TAP_TARGET)
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: tokens::SPACE_6,
                right: tokens::SPACE_6,
            })
            .style(|_theme, status| primary_pill_style(status))
            .on_press_maybe(enabled.then(|| match session.step {
                Step::Done => Message::OnboardingInboxPressed,
                _ => Message::OnboardingPrimaryPressed,
            }));

        let pill = focus_ring(pill, focused);
        match session.primary_description() {
            Some(description) => tooltip(pill, body_text(description), tooltip::Position::Top)
                .style(|_theme| icon_tooltip_style())
                .into(),
            None => pill,
        }
    }

    /// One icon field: lead glyph, persistent accessible name, optional trailing tools.
    #[allow(clippy::too_many_arguments)]
    fn icon_field<'a>(
        &'a self,
        icon: icons::IconKind,
        name: &'static str,
        value: &str,
        secure: bool,
        id: &'static str,
        focused: bool,
        invalid: bool,
        on_input: impl Fn(String) -> Message + 'a,
        trailing: Trailing,
    ) -> Element<'a, Message> {
        let (border_color, border_width) = if invalid {
            (tokens::DANGER, tokens::FOCUS_RING_WIDTH)
        } else if focused {
            (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
        } else {
            (tokens::BORDER_CONTROL, tokens::HAIRLINE_WIDTH)
        };

        let mut tools = row![].spacing(tokens::SPACE_1).align_y(Alignment::Center);
        match trailing {
            Trailing::None => {}
            Trailing::Alert => {
                if invalid {
                    tools = tools.push(icons::icon(icons::IconKind::Alert, 16.0, tokens::DANGER));
                }
            }
            Trailing::Eye {
                visible,
                label,
                focused,
                on_press,
            } => {
                tools = tools.push(tooltip_icon_button(
                    if visible {
                        icons::IconKind::EyeOff
                    } else {
                        icons::IconKind::Eye
                    },
                    icons::ICON_SIZE_SM,
                    32.0,
                    label,
                    IconButtonStyle::Normal {
                        active: false,
                        focused,
                    },
                    Some(on_press),
                    tooltip::Position::Top,
                ));
            }
            Trailing::HelpAndEye {
                help,
                visible,
                eye_label,
                eye_focused,
                eye,
            } => {
                tools = tools.push(tooltip_icon_button(
                    icons::IconKind::Help,
                    icons::ICON_SIZE_SM,
                    32.0,
                    copy::WHICH_PASSWORD,
                    IconButtonStyle::Normal {
                        active: false,
                        focused: self.onboarding_focused(&OnboardingFocus::PasswordHelp),
                    },
                    Some(help),
                    tooltip::Position::Top,
                ));
                tools = tools.push(tooltip_icon_button(
                    if visible {
                        icons::IconKind::EyeOff
                    } else {
                        icons::IconKind::Eye
                    },
                    icons::ICON_SIZE_SM,
                    32.0,
                    eye_label,
                    IconButtonStyle::Normal {
                        active: false,
                        focused: eye_focused,
                    },
                    Some(eye),
                    tooltip::Position::Top,
                ));
            }
        }

        let input = text_input(name, value)
            .id(iced::widget::Id::new(id))
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .width(Fill)
            .padding(0)
            .secure(secure)
            .style(|_theme, _status| bare_input_style())
            .on_input(on_input);

        container(
            row![
                icons::icon(
                    icon,
                    icons::ICON_SIZE,
                    if invalid {
                        tokens::DANGER
                    } else if focused {
                        tokens::PRIMARY
                    } else {
                        tokens::INK_MUTED
                    }
                ),
                input,
                tools,
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill),
        )
        .height(Length::Fixed(54.0))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: 0.0,
            right: tokens::SPACE_2,
        })
        .style(move |_theme| container::Style {
            border: Border {
                color: border_color,
                width: border_width,
                radius: 0.0.into(),
            },
            ..container::Style::default()
        })
        .into()
    }

    // ---- Help modal ----

    pub(in crate::app) fn view_onboarding_help_overlay<'a>(
        &'a self,
        help: &'a HelpState,
    ) -> Element<'a, Message> {
        let scrim =
            container(center(opaque(self.view_onboarding_help(help))).padding(tokens::SPACE_4))
                .width(Fill)
                .height(Fill)
                .style(|_theme| container::Style {
                    background: Some(Background::Color(tokens::SCRIM)),
                    ..container::Style::default()
                });
        opaque(mouse_area(scrim).on_press(Message::OnboardingCloseHelp))
    }

    fn view_onboarding_help<'a>(&'a self, help: &'a HelpState) -> Element<'a, Message> {
        let session = self.onboarding.as_ref();
        let copy_state = session
            .map(|session| session.copy_state)
            .unwrap_or(CopyState::Idle);
        let email_empty = session
            .map(|session| session.email.trim().is_empty())
            .unwrap_or(true);

        let close = tooltip_icon_button(
            icons::IconKind::Close,
            icons::ICON_SIZE,
            38.0,
            control_names().close,
            IconButtonStyle::Normal {
                active: false,
                focused: self.onboarding_focused(&OnboardingFocus::HelpClose),
            },
            Some(Message::OnboardingCloseHelp),
            tooltip::Position::Left,
        );

        let mut body = column![].spacing(tokens::SPACE_3).width(Fill);
        let mut footer = row![].spacing(tokens::SPACE_2).align_y(Alignment::Center);
        let title;

        match &help.mode {
            HelpMode::Provider => {
                let (heading, intro, rows) = copy::provider_help();
                title = heading;
                body = body.push(body_text(intro));
                for row in rows {
                    body = body.push(
                        column![
                            text(row.name)
                                .size(tokens::LABEL_LG.size)
                                .line_height(tokens::LABEL_LG.line_height)
                                .font(tokens::LABEL_LG.font)
                                .color(tokens::INK_PRIMARY),
                            body_text(row.hint),
                        ]
                        .spacing(tokens::SPACE_1)
                        .width(Fill),
                    );
                }
            }
            HelpMode::Password(provider) => {
                let content = copy::password_help(*provider);
                title = content.title;
                if help.trigger != super::HelpTrigger::PasswordHelp {
                    let first_line = match help.trigger {
                        super::HelpTrigger::RowHelp(protocol) => session
                            .and_then(|session| session.failures.for_protocol(protocol))
                            .map(|failure| copy::failure_sentence(&failure.message))
                            .unwrap_or_else(|| copy::auth_first_line(*provider).to_owned()),
                        _ => copy::auth_first_line(*provider).to_owned(),
                    };
                    body = body.push(body_text(&first_line));
                }
                body = body.push(body_text(content.intro));
                for (index, step) in content.steps.iter().enumerate() {
                    body = body.push(
                        row![
                            text(format!("{}.", index + 1))
                                .size(tokens::LABEL_MD.size)
                                .line_height(tokens::LABEL_MD.line_height)
                                .font(tokens::LABEL_MD.font)
                                .color(tokens::PRIMARY),
                            body_text(*step),
                        ]
                        .spacing(tokens::SPACE_2)
                        .align_y(Alignment::Start)
                        .width(Fill),
                    );
                }
                body = body.push(note_box(content.note));
                body = body.push(body_text(content.security));

                let copy_label = if copy_state == CopyState::Copied {
                    copy::COPIED
                } else {
                    copy::COPY_EMAIL
                };
                let copy_focused = self.onboarding_focused(&OnboardingFocus::HelpCopy);
                let copy_button = button(
                    text(copy_label)
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font),
                )
                .height(tokens::tap_height(self.window_width))
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(move |_theme, status| modal_cancel_button_style(copy_focused, status))
                .on_press_maybe(
                    (!email_empty && copy_state != CopyState::Copied)
                        .then_some(Message::OnboardingCopyEmail),
                );
                let copy_button: Element<'_, Message> = if email_empty {
                    tooltip(
                        copy_button,
                        body_text(copy::COPY_EMAIL_EMPTY),
                        tooltip::Position::Top,
                    )
                    .style(|_theme| icon_tooltip_style())
                    .into()
                } else {
                    copy_button.into()
                };
                footer = footer.push(copy_button);
                if let Some(link) = content.link {
                    let link_focused = self.onboarding_focused(&OnboardingFocus::HelpLink);
                    let link_button = button(
                        text(link.label())
                            .size(tokens::LABEL_LG.size)
                            .line_height(tokens::LABEL_LG.line_height)
                            .font(tokens::LABEL_LG.font),
                    )
                    .height(tokens::tap_height(self.window_width))
                    .padding(Padding {
                        top: tokens::SPACE_2,
                        bottom: tokens::SPACE_2,
                        left: tokens::SPACE_3,
                        right: tokens::SPACE_3,
                    })
                    .style(move |_theme, status| modal_cancel_button_style(link_focused, status))
                    .on_press(Message::OnboardingOpenExternalLink(link));
                    footer = footer.push(link_button);
                }
            }
            HelpMode::Error(failure) => {
                title = copy::ERROR_TITLE;
                body = body.push(body_text(copy::failure_sentence(&failure.message)));
            }
            HelpMode::Save(layer) => {
                title = copy::SAVE_TITLE;
                body = body.push(body_text(copy::save_layer_sentence(*layer)));
                body = body.push(body_text(copy::SAVE_NOT_SAVED));
            }
        }

        let done_focused = self.onboarding_focused(&OnboardingFocus::HelpDone);
        footer = footer.push(space().width(Fill));
        footer = footer.push(
            button(
                text(copy::DONE)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font),
            )
            .height(tokens::tap_height(self.window_width))
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_4,
                right: tokens::SPACE_4,
            })
            .style(move |_theme, status| modal_cancel_button_style(done_focused, status))
            .on_press(Message::OnboardingCloseHelp),
        );

        let header = row![
            text(title)
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
            close,
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        container(
            column![
                header,
                scrollable(body)
                    .height(Fill)
                    .direction(quiet_vertical_scrollbar())
                    .style(|_theme, status| quiet_scrollbar_style(status)),
                footer,
            ]
            .spacing(tokens::SPACE_4)
            .width(Fill)
            .height(Fill),
        )
        .width(Fill)
        .height(Length::Fixed(
            (self.mailbox.viewport_height - tokens::SPACE_8).max(240.0),
        ))
        .max_width(tokens::MODAL_MAX_WIDTH)
        .padding(tokens::SPACE_6)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_PURE)),
            text_color: Some(tokens::INK_PRIMARY),
            border: Border {
                color: tokens::BORDER_CONTROL,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_MD.into(),
            },
            shadow: tokens::LAYER_3_SHADOW,
            snap: true,
        })
        .into()
    }
}

/// Wraps an icon field in the accessible-name/description tooltip used by the Email example.
fn described<'a>(
    field: Element<'a, Message>,
    name: &'static str,
    description: Option<&str>,
) -> Element<'a, Message> {
    let mut body = column![
        text(name)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_PRIMARY),
    ]
    .spacing(tokens::SPACE_1)
    .width(Length::Shrink);
    if let Some(description) = description {
        body = body.push(body_text(description));
    }
    tooltip(field, body, tooltip::Position::Bottom)
        .style(|_theme| icon_tooltip_style())
        .into()
}

fn column_label(label: &'static str) -> Element<'static, Message> {
    text(label)
        .size(tokens::LABEL_SM.size)
        .line_height(tokens::LABEL_SM.line_height)
        .font(tokens::LABEL_SM.font)
        .color(tokens::INK_MUTED)
        .into()
}

fn body_text(label: impl Into<String>) -> Element<'static, Message> {
    text(label.into())
        .size(tokens::BODY_MD.size)
        .line_height(tokens::BODY_MD.line_height)
        .font(tokens::BODY_MD.font)
        .color(tokens::INK_SECONDARY)
        .into()
}

fn note_box(label: impl Into<String>) -> Element<'static, Message> {
    container(body_text(label))
        .width(Fill)
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::WARNING_SOFT)),
            border: Border {
                color: tokens::WARNING,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_XS.into(),
            },
            ..container::Style::default()
        })
        .into()
}

fn layout_pair<'a>(
    left: Element<'a, Message>,
    right: Element<'a, Message>,
) -> Element<'a, Message> {
    row![container(left).width(Fill), container(right).width(Fill)]
        .spacing(tokens::SPACE_4)
        .align_y(Alignment::Start)
        .width(Fill)
        .into()
}

fn bare_input_style() -> text_input::Style {
    text_input::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_NONE.into(),
        },
        icon: tokens::INK_MUTED,
        placeholder: tokens::INK_MUTED,
        value: tokens::INK_PRIMARY,
        selection: tokens::PRIMARY_SOFT,
    }
}
