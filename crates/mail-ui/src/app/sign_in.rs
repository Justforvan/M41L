//! Sign In and Edit Account form state, update handlers, and Light Calm views.

use std::sync::Arc;

use iced::widget::{
    Svg, button, column, container, row, scrollable, space, svg, text, text_input, tooltip,
};
use iced::{Alignment, Element, Fill, Padding, Task};
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountSummary, AddAccountRequest, ProviderKind, TlsMode,
    UpdateAccountConnectionRequest,
};
use mail_core::presets::{ALL_PROVIDERS, preset_for};

use super::widgets::{
    IconButtonStyle, disclosure_button_style, field_label, hairline_rule, input_style,
    preset_button_style, primary_pill_style, secondary_button_style, tls_mode_row,
    tooltip_icon_button,
};
use super::{ActiveSurface, AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

/// Distinguishes initial/additional account onboarding from editing an existing account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInMode {
    Add { return_to_preferences: bool },
    Edit { account_id: AccountId },
}

/// Interactive state for the `UX-DR16` Sign In form (add and edit modes).
#[derive(Debug, Clone)]
pub struct SignInForm {
    pub mode: SignInMode,
    pub provider: ProviderKind,
    pub email: String,
    pub password: SecretString,
    pub display_name: String,
    pub from_email: String,
    pub servers_expanded: bool,
    pub imap_host: String,
    pub imap_port: String,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    imap_username_custom: bool,
    pub smtp_host: String,
    pub smtp_port: String,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    smtp_username_custom: bool,
    pub connecting: bool,
}

impl Default for SignInForm {
    fn default() -> Self {
        Self::new()
    }
}

impl SignInForm {
    /// Initializes Sign In defaulted to the local static `iCloud` preset.
    pub fn new() -> Self {
        Self::new_add(false)
    }

    /// Initializes Sign In for adding an additional account launched from Mailbox Preferences.
    pub fn for_add_from_preferences() -> Self {
        Self::new_add(true)
    }

    fn new_add(return_to_preferences: bool) -> Self {
        let preset = preset_for(ProviderKind::ICloud);
        Self {
            mode: SignInMode::Add {
                return_to_preferences,
            },
            provider: preset.provider_kind,
            email: String::new(),
            password: SecretString::new(String::new()),
            display_name: String::new(),
            from_email: String::new(),
            servers_expanded: false,
            imap_host: preset.imap_host.to_owned(),
            imap_port: preset.imap_port.to_string(),
            imap_tls_mode: preset.imap_tls_mode,
            imap_username: String::new(),
            imap_username_custom: false,
            smtp_host: preset.smtp_host.to_owned(),
            smtp_port: preset.smtp_port.to_string(),
            smtp_tls_mode: preset.smtp_tls_mode,
            smtp_username: String::new(),
            smtp_username_custom: false,
            connecting: false,
        }
    }

    /// Initializes Sign In in edit mode prefilled from an existing account with blank password.
    pub fn for_edit(account: &AccountSummary) -> Self {
        let email = account.smtp_username.clone();
        let imap_username_custom = account.imap_username != email;
        Self {
            mode: SignInMode::Edit {
                account_id: account.account_id.clone(),
            },
            provider: account.provider_kind,
            email,
            password: SecretString::new(String::new()),
            display_name: account.display_name.clone(),
            from_email: String::new(),
            servers_expanded: true,
            imap_host: account.imap_host.clone(),
            imap_port: account.imap_port.to_string(),
            imap_tls_mode: account.imap_tls_mode,
            imap_username: account.imap_username.clone(),
            imap_username_custom,
            smtp_host: account.smtp_host.clone(),
            smtp_port: account.smtp_port.to_string(),
            smtp_tls_mode: account.smtp_tls_mode,
            smtp_username: account.smtp_username.clone(),
            smtp_username_custom: false,
            connecting: false,
        }
    }

    pub fn is_edit(&self) -> bool {
        matches!(self.mode, SignInMode::Edit { .. })
    }

    /// Applies static local preset connection defaults while preserving entered user fields.
    pub fn select_preset(&mut self, kind: ProviderKind) {
        let preset = preset_for(kind);
        self.provider = preset.provider_kind;
        self.imap_host = preset.imap_host.to_owned();
        self.imap_port = preset.imap_port.to_string();
        self.imap_tls_mode = preset.imap_tls_mode;
        self.smtp_host = preset.smtp_host.to_owned();
        self.smtp_port = preset.smtp_port.to_string();
        self.smtp_tls_mode = preset.smtp_tls_mode;
        if kind == ProviderKind::Custom {
            self.servers_expanded = true;
        }
    }

    /// Updates primary `Email` and mirrors into non-overridden IMAP/SMTP usernames.
    pub fn set_email(&mut self, value: String) {
        if !self.imap_username_custom {
            self.imap_username = value.clone();
        }
        if !self.smtp_username_custom {
            self.smtp_username = value.clone();
        }
        self.email = value;
    }

    /// Sets an explicit IMAP username override inside `Servers`.
    pub fn set_imap_username(&mut self, value: String) {
        self.imap_username_custom = !value.trim().is_empty() && value != self.email;
        self.imap_username = value;
    }

    /// Sets an explicit SMTP username override inside `Servers`.
    pub fn set_smtp_username(&mut self, value: String) {
        self.smtp_username_custom = !value.trim().is_empty() && value != self.email;
        self.smtp_username = value;
    }

    /// Returns the conditional Rule 4 hint when `iCloud` is selected.
    pub fn active_hint(&self) -> Option<&'static str> {
        preset_for(self.provider).hint
    }

    /// Builds an `AddAccountRequest` from the current form values.
    pub fn build_request(&self) -> Result<AddAccountRequest, &'static str> {
        let imap_port = parse_port(&self.imap_port, "Invalid IMAP port")?;
        let smtp_port = parse_port(&self.smtp_port, "Invalid SMTP port")?;

        let imap_username = if self.imap_username.trim().is_empty() {
            self.email.clone()
        } else {
            self.imap_username.clone()
        };
        let smtp_username = if self.smtp_username.trim().is_empty() {
            self.email.clone()
        } else {
            self.smtp_username.clone()
        };

        Ok(AddAccountRequest {
            provider_kind: self.provider,
            display_name: self.display_name.clone(),
            from_email: self.from_email.clone(),
            imap_host: self.imap_host.clone(),
            imap_port,
            imap_tls_mode: self.imap_tls_mode,
            imap_username,
            imap_password: self.password.clone(),
            smtp_host: self.smtp_host.clone(),
            smtp_port,
            smtp_tls_mode: self.smtp_tls_mode,
            smtp_username,
            smtp_password: self.password.clone(),
        })
    }

    /// Builds an `UpdateAccountConnectionRequest` in edit mode (blank password maps to `None`).
    pub fn build_update_request(&self) -> Result<UpdateAccountConnectionRequest, &'static str> {
        let SignInMode::Edit { account_id } = &self.mode else {
            return Err("Account not found");
        };
        let imap_port = parse_port(&self.imap_port, "Invalid IMAP port")?;
        let smtp_port = parse_port(&self.smtp_port, "Invalid SMTP port")?;

        let imap_username = if self.imap_username.trim().is_empty() {
            self.email.clone()
        } else {
            self.imap_username.clone()
        };
        let smtp_username = if self.smtp_username.trim().is_empty() {
            self.email.clone()
        } else {
            self.smtp_username.clone()
        };
        let replacement_password = if self.password.expose_secret().is_empty() {
            None
        } else {
            Some(self.password.clone())
        };

        Ok(UpdateAccountConnectionRequest {
            account_id: account_id.clone(),
            provider_kind: self.provider,
            display_name: self.display_name.clone(),
            imap_host: self.imap_host.clone(),
            imap_port,
            imap_tls_mode: self.imap_tls_mode,
            imap_username,
            imap_password: replacement_password.clone(),
            smtp_host: self.smtp_host.clone(),
            smtp_port,
            smtp_tls_mode: self.smtp_tls_mode,
            smtp_username,
            smtp_password: replacement_password,
        })
    }
}

fn parse_port(raw: &str, err_msg: &'static str) -> Result<u16, &'static str> {
    let port: u16 = raw.trim().parse().map_err(|_| err_msg)?;
    if port == 0 {
        return Err(err_msg);
    }
    Ok(port)
}

impl AppState {
    pub(super) fn handle_connect_submitted(&mut self) -> Task<Message> {
        if self.shutting_down || self.sign_in.connecting {
            return Task::none();
        }
        match self.sign_in.mode {
            SignInMode::Add { .. } => {
                let req = match self.sign_in.build_request() {
                    Ok(req) => req,
                    Err(validation_err) => {
                        self.error_banner = Some(validation_err.to_owned());
                        return Task::none();
                    }
                };
                self.sign_in_seq = self.sign_in_seq.wrapping_add(1);
                let seq = self.sign_in_seq;
                self.sign_in.connecting = true;
                self.error_banner = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.add_account(req)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::AddAccountCompleted(seq, res),
                )
            }
            SignInMode::Edit { .. } => {
                let req = match self.sign_in.build_update_request() {
                    Ok(req) => req,
                    Err(validation_err) => {
                        self.error_banner = Some(validation_err.to_owned());
                        return Task::none();
                    }
                };
                self.sign_in_seq = self.sign_in_seq.wrapping_add(1);
                let seq = self.sign_in_seq;
                self.sign_in.connecting = true;
                self.error_banner = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.update_account_connection(req)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::UpdateAccountCompleted(seq, res),
                )
            }
        }
    }

    pub(super) fn handle_cancel_sign_in(&mut self) -> Task<Message> {
        if self.sign_in.connecting || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        let return_to_preferences = matches!(
            self.sign_in.mode,
            SignInMode::Edit { .. }
                | SignInMode::Add {
                    return_to_preferences: true
                }
        );
        self.reset_sign_in(SignInForm::new());
        self.error_banner = None;
        self.surface = if return_to_preferences {
            ActiveSurface::Preferences
        } else {
            ActiveSurface::MailboxList
        };
        Task::none()
    }

    pub(super) fn handle_add_account_completed(
        &mut self,
        seq: u64,
        result: Result<AccountSummary, String>,
    ) -> Task<Message> {
        if seq != self.sign_in_seq {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if self.shutting_down {
                    self.sign_in.connecting = false;
                    return Task::none();
                }
                let return_to_preferences = matches!(
                    self.sign_in.mode,
                    SignInMode::Add {
                        return_to_preferences: true
                    }
                );
                if self.snapshot.settings.default_account_id.is_none() {
                    self.snapshot.settings.default_account_id = Some(summary.account_id.clone());
                }
                if !self
                    .snapshot
                    .accounts
                    .iter()
                    .any(|acct| acct.account_id == summary.account_id)
                {
                    self.snapshot.accounts.push(summary);
                }
                self.reset_sign_in(SignInForm::new());
                self.surface = if return_to_preferences {
                    ActiveSurface::Preferences
                } else {
                    ActiveSurface::MailboxList
                };
                self.error_banner = None;
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                self.sign_in.connecting = false;
                if self.shutting_down {
                    return Task::none();
                }
                self.error_banner = Some(err_msg);
                Task::none()
            }
        }
    }

    pub(super) fn handle_update_account_completed(
        &mut self,
        seq: u64,
        result: Result<AccountSummary, String>,
    ) -> Task<Message> {
        if seq != self.sign_in_seq {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if self.shutting_down {
                    self.sign_in.connecting = false;
                    return Task::none();
                }
                let _ = self.next_test_seq(&summary.account_id);
                self.testing_accounts.remove(&summary.account_id);
                self.account_statuses.remove(&summary.account_id);
                if let Some(slot) = self
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|acct| acct.account_id == summary.account_id)
                {
                    *slot = summary;
                } else {
                    self.snapshot.accounts.push(summary);
                }
                self.reset_sign_in(SignInForm::new());
                self.surface = ActiveSurface::Preferences;
                self.error_banner = None;
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                self.sign_in.connecting = false;
                if self.shutting_down {
                    return Task::none();
                }
                self.error_banner = Some(err_msg);
                Task::none()
            }
        }
    }

    pub(super) fn view_sign_in(&self) -> Element<'_, Message> {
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
                IconButtonStyle::Normal { active: false },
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
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_2,
                right: tokens::SPACE_2,
            })
            .style(move |_theme, status| preset_button_style(selected, status))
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
                "name@icloud.com",
                false,
                false,
                Message::EmailChanged,
            ))
            .push(self.labeled_input(
                "Password",
                self.sign_in.password.expose_secret(),
                password_placeholder,
                true,
                false,
                |raw| Message::PasswordChanged(SecretString::new(raw)),
            ))
            .push(self.labeled_input(
                "Name",
                &self.sign_in.display_name,
                "",
                false,
                false,
                Message::DisplayNameChanged,
            ));

        if !is_edit {
            stack = stack.push(self.labeled_input(
                "From",
                &self.sign_in.from_email,
                "hello@domain.example",
                false,
                false,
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
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_1,
            right: tokens::SPACE_1,
        })
        .style(|_theme, status| disclosure_button_style(status))
        .on_press(Message::ToggleServers);

        stack = stack.push(hairline_rule()).push(servers_toggle);

        if self.sign_in.servers_expanded {
            stack = stack.push(self.view_servers_panel());
        }

        let primary_label = if is_edit { "Save" } else { "Connect" };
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
            .style(|_theme, status| secondary_button_style(status))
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
                right: gutter_x,
            })
            .center_x(Fill);

        scrollable(centered).width(Fill).height(Fill).into()
    }

    fn view_servers_panel(&self) -> Element<'_, Message> {
        let imap_row = row![
            column![
                field_label("Host"),
                self.styled_text_input(
                    &self.sign_in.imap_host,
                    "imap.example.com",
                    false,
                    true,
                    Message::ImapHostChanged,
                ),
            ]
            .spacing(tokens::SPACE_1)
            .width(Fill),
            column![
                field_label("Port"),
                self.styled_text_input(
                    &self.sign_in.imap_port,
                    "993",
                    false,
                    true,
                    Message::ImapPortChanged,
                )
                .width(tokens::PORT_INPUT_WIDTH),
            ]
            .spacing(tokens::SPACE_1),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        let imap_tls = tls_mode_row(
            self.sign_in.imap_tls_mode,
            self.sign_in.connecting,
            Message::ImapTlsModeSelected,
        );

        let smtp_row = row![
            column![
                field_label("Host"),
                self.styled_text_input(
                    &self.sign_in.smtp_host,
                    "smtp.example.com",
                    false,
                    true,
                    Message::SmtpHostChanged,
                ),
            ]
            .spacing(tokens::SPACE_1)
            .width(Fill),
            column![
                field_label("Port"),
                self.styled_text_input(
                    &self.sign_in.smtp_port,
                    "587",
                    false,
                    true,
                    Message::SmtpPortChanged,
                )
                .width(tokens::PORT_INPUT_WIDTH),
            ]
            .spacing(tokens::SPACE_1),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        let smtp_tls = tls_mode_row(
            self.sign_in.smtp_tls_mode,
            self.sign_in.connecting,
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
                Message::SmtpUsernameChanged,
            ),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill)
        .into()
    }

    fn labeled_input<'a>(
        &self,
        label: &'static str,
        value: &str,
        placeholder: &str,
        secure: bool,
        mono: bool,
        on_input: impl Fn(String) -> Message + 'a,
    ) -> Element<'a, Message> {
        column![
            field_label(label),
            self.styled_text_input(value, placeholder, secure, mono, on_input),
        ]
        .spacing(tokens::SPACE_1)
        .width(Fill)
        .into()
    }

    fn styled_text_input<'a>(
        &self,
        value: &str,
        placeholder: &str,
        secure: bool,
        mono: bool,
        on_input: impl Fn(String) -> Message + 'a,
    ) -> text_input::TextInput<'a, Message> {
        let scale = if mono { tokens::MONO_SM } else { tokens::BODY_MD };
        let input = text_input(placeholder, value)
            .font(scale.font)
            .size(scale.size)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .secure(secure)
            .style(|_theme, status| input_style(status));

        if self.sign_in.connecting {
            input
        } else {
            input
                .on_input(on_input)
                .on_submit(Message::ConnectSubmitted)
        }
    }
}
