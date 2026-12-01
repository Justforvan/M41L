//! MVU application state, `CoreHandle` event subscriptions, Light Calm surfaces, and shutdown hook.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use iced::futures::{SinkExt, Stream};
use iced::widget::{
    Svg, button, column, container, row, rule, scrollable, space, svg, text, text_input, tooltip,
};
use iced::{
    Alignment, Background, Border, Color, Element, Fill, Padding, Shadow, Size, Subscription, Task,
    Theme, stream, window,
};

use mail_core::credentials::SecretString;
use mail_core::domain::{AccountSummary, AddAccountRequest, AppSnapshot, ProviderKind, TlsMode};
use mail_core::presets::{ALL_PROVIDERS, preset_for};
use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};

use crate::theme::{icons, tokens};

/// Top-level single-canvas surfaces in M41L.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    SignIn,
    MailboxList,
    Preferences,
}

/// Interactive state for the `UX-DR16` Sign In form.
#[derive(Debug, Clone)]
pub struct SignInForm {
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
        let preset = preset_for(ProviderKind::ICloud);
        Self {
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
}

fn parse_port(raw: &str, err_msg: &'static str) -> Result<u16, &'static str> {
    let port: u16 = raw.trim().parse().map_err(|_| err_msg)?;
    if port == 0 {
        return Err(err_msg);
    }
    Ok(port)
}

/// Root Iced MVU application state.
pub struct AppState {
    core: Arc<CoreHandle>,
    snapshot: AppSnapshot,
    surface: ActiveSurface,
    sign_in: SignInForm,
    error_banner: Option<String>,
    snapshot_seq: u64,
    shutting_down: bool,
    window_width: f32,
}

/// Messages driving `AppState` transitions.
#[derive(Debug, Clone)]
pub enum Message {
    WindowResized(Size),
    CloseRequested(window::Id),
    ShutdownCompleted(window::Id, Result<(), String>),
    CoreControl(CoreEvent),
    CoreRefresh(RefreshSignal),
    SnapshotLoaded(u64, Result<AppSnapshot, String>),
    SelectPreset(ProviderKind),
    EmailChanged(String),
    PasswordChanged(SecretString),
    DisplayNameChanged(String),
    FromEmailChanged(String),
    ToggleServers,
    ImapHostChanged(String),
    ImapPortChanged(String),
    ImapTlsModeSelected(TlsMode),
    ImapUsernameChanged(String),
    SmtpHostChanged(String),
    SmtpPortChanged(String),
    SmtpTlsModeSelected(TlsMode),
    SmtpUsernameChanged(String),
    ConnectSubmitted,
    AddAccountCompleted(Result<AccountSummary, String>),
    OpenPreferences,
    BackToInbox,
}

impl AppState {
    /// Initializes `AppState` directly from the pre-loaded `CoreHandle` and initial SQLite snapshot.
    pub fn new(core: Arc<CoreHandle>, snapshot: AppSnapshot) -> (Self, Task<Message>) {
        let surface = if snapshot.accounts.is_empty() {
            ActiveSurface::SignIn
        } else {
            ActiveSurface::MailboxList
        };
        (
            Self {
                core,
                snapshot,
                surface,
                sign_in: SignInForm::new(),
                error_banner: None,
                snapshot_seq: 0,
                shutting_down: false,
                window_width: tokens::DEFAULT_WINDOW_WIDTH,
            },
            Task::none(),
        )
    }

    pub fn title(&self) -> String {
        String::from("m41 mail")
    }

    pub fn theme(&self) -> Theme {
        tokens::light_calm_theme()
    }

    /// Resolves the active account using `app_settings.default_account_id` with fallback to oldest account.
    pub fn active_account(&self) -> Option<&AccountSummary> {
        if let Some(default_id) = &self.snapshot.settings.default_account_id
            && let Some(acct) = self
                .snapshot
                .accounts
                .iter()
                .find(|a| &a.account_id == default_id)
        {
            return Some(acct);
        }
        self.snapshot.accounts.first()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowResized(size) => {
                self.window_width = size.width;
                Task::none()
            }
            Message::CloseRequested(window_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.shutting_down = true;
                let core = Arc::clone(&self.core);
                Task::perform(shutdown_core(core), move |res| {
                    Message::ShutdownCompleted(window_id, res)
                })
            }
            Message::ShutdownCompleted(window_id, result) => {
                if let Err(err) = result {
                    tracing::error!(target: "mail_ui::shutdown", "graceful_shutdown_failed={err}");
                }
                window::close(window_id)
            }
            Message::CoreControl(CoreEvent::SnapshotReady)
            | Message::CoreRefresh(RefreshSignal::SnapshotChanged) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.reload_snapshot_task()
            }
            Message::SnapshotLoaded(seq, Ok(snapshot)) => {
                if self.shutting_down || seq < self.snapshot_seq {
                    return Task::none();
                }
                let should_clear_banner = !snapshot.accounts.is_empty()
                    || self.surface != ActiveSurface::SignIn
                    || self.error_banner.as_deref() == Some("Storage read failed");
                if snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::SignIn;
                } else if self.surface == ActiveSurface::SignIn {
                    self.surface = ActiveSurface::MailboxList;
                }
                self.snapshot = snapshot;
                if should_clear_banner {
                    self.error_banner = None;
                }
                Task::none()
            }
            Message::SnapshotLoaded(seq, Err(err)) => {
                if self.shutting_down || seq < self.snapshot_seq {
                    return Task::none();
                }
                tracing::error!(target: "mail_ui::snapshot", "snapshot_reload_failed={err}");
                self.error_banner = Some(String::from("Storage read failed"));
                Task::none()
            }
            Message::SelectPreset(kind) => {
                if !self.sign_in.connecting {
                    self.sign_in.select_preset(kind);
                    self.error_banner = None;
                }
                Task::none()
            }
            Message::EmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_email(val);
                }
                Task::none()
            }
            Message::PasswordChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.password = val;
                }
                Task::none()
            }
            Message::DisplayNameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.display_name = val;
                }
                Task::none()
            }
            Message::FromEmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.from_email = val;
                }
                Task::none()
            }
            Message::ToggleServers => {
                self.sign_in.servers_expanded = !self.sign_in.servers_expanded;
                Task::none()
            }
            Message::ImapHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_host = val;
                }
                Task::none()
            }
            Message::ImapPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_port = val;
                }
                Task::none()
            }
            Message::ImapTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_tls_mode = mode;
                }
                Task::none()
            }
            Message::ImapUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_imap_username(val);
                }
                Task::none()
            }
            Message::SmtpHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_host = val;
                }
                Task::none()
            }
            Message::SmtpPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_port = val;
                }
                Task::none()
            }
            Message::SmtpTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_tls_mode = mode;
                }
                Task::none()
            }
            Message::SmtpUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_smtp_username(val);
                }
                Task::none()
            }
            Message::ConnectSubmitted => {
                if self.shutting_down || self.sign_in.connecting {
                    return Task::none();
                }
                let req = match self.sign_in.build_request() {
                    Ok(req) => req,
                    Err(validation_err) => {
                        self.error_banner = Some(validation_err.to_owned());
                        return Task::none();
                    }
                };
                self.sign_in.connecting = true;
                self.error_banner = None;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move { core.add_account(req).await.map_err(|err| err.to_string()) },
                    Message::AddAccountCompleted,
                )
            }
            Message::AddAccountCompleted(Ok(summary)) => {
                if self.shutting_down {
                    self.sign_in.connecting = false;
                    return Task::none();
                }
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
                self.sign_in = SignInForm::new();
                self.surface = ActiveSurface::MailboxList;
                self.error_banner = None;
                self.reload_snapshot_task()
            }
            Message::AddAccountCompleted(Err(err_msg)) => {
                self.sign_in.connecting = false;
                if self.shutting_down {
                    return Task::none();
                }
                self.error_banner = Some(err_msg);
                Task::none()
            }
            Message::OpenPreferences => {
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::Preferences;
                }
                Task::none()
            }
            Message::BackToInbox => {
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::MailboxList;
                }
                Task::none()
            }
        }
    }

    fn reload_snapshot_task(&mut self) -> Task<Message> {
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1);
        let seq = self.snapshot_seq;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move { core.snapshot().await.map_err(|err| err.to_string()) },
            move |res| Message::SnapshotLoaded(seq, res),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            window::close_requests().map(Message::CloseRequested),
            window::resize_events().map(|(_id, size)| Message::WindowResized(size)),
            Subscription::run_with(CoreSubKey(Arc::clone(&self.core)), core_event_stream),
        ])
    }

    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
            ActiveSurface::Preferences => self.view_preferences(),
        };

        container(content)
            .width(Fill)
            .height(Fill)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::CANVAS)),
                text_color: Some(tokens::INK_PRIMARY),
                ..container::Style::default()
            })
            .into()
    }

    fn view_sign_in(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_AUTH_WIDTH)
            .height(tokens::LOGO_AUTH_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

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
            row![logo].align_y(Alignment::Center),
            text("Sign in")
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
                "",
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
            ))
            .push(self.labeled_input(
                "From",
                &self.sign_in.from_email,
                "hello@domain.example",
                false,
                false,
                Message::FromEmailChanged,
            ));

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

        let connect_btn = button(
            container(
                text("Connect")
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

        stack = stack.push(connect_btn);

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

    fn view_mailbox_list(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let icon_btn_size = tokens::icon_button_size(self.window_width);

        let mut header = row![
            logo,
            text("Inbox")
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        if let Some(account) = self.active_account() {
            header = header.push(account_badge(account));
        }

        let prefs_btn = tooltip(
            button(
                container(icons::icon(
                    icons::IconKind::Preferences,
                    icons::ICON_SIZE,
                    tokens::INK_PRIMARY,
                ))
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill),
            )
            .width(icon_btn_size)
            .height(icon_btn_size)
            .style(|_theme, status| icon_button_style(status))
            .on_press(Message::OpenPreferences),
            tooltip_label("Preferences"),
            tooltip::Position::Bottom,
        )
        .style(|_theme| tooltip_container_style());

        header = header.push(prefs_btn);

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_6);

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        body = body
            .push(space().height(Fill))
            .push(
                container(
                    text("All Clear")
                        .size(tokens::DISPLAY_LG.size)
                        .line_height(tokens::DISPLAY_LG.line_height)
                        .font(tokens::DISPLAY_LG.font)
                        .color(tokens::INK_PRIMARY),
                )
                .center_x(Fill),
            )
            .push(space().height(Fill))
            .width(Fill)
            .height(Fill);

        container(body)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x,
            })
            .into()
    }

    fn view_preferences(&self) -> Element<'_, Message> {
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let back_btn = tooltip(
            button(
                container(icons::icon(
                    icons::IconKind::Back,
                    icons::ICON_SIZE,
                    tokens::INK_PRIMARY,
                ))
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill),
            )
            .width(icon_btn_size)
            .height(icon_btn_size)
            .style(|_theme, status| icon_button_style(status))
            .on_press(Message::BackToInbox),
            tooltip_label("Back"),
            tooltip::Position::Bottom,
        )
        .style(|_theme| tooltip_container_style());

        let header = row![
            back_btn,
            text("Preferences")
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        let mut accounts_col = column![
            text("Accounts")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            hairline_rule(),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill);

        for acct in &self.snapshot.accounts {
            let from_email = acct
                .sender_identities
                .iter()
                .find(|id| id.is_default)
                .or_else(|| acct.sender_identities.first())
                .map(|id| id.email_address.as_str())
                .unwrap_or(acct.imap_username.as_str());
            let provider_label = preset_for(acct.provider_kind).label;

            let acct_row = row![
                column![
                    text(acct.display_name.as_str())
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font)
                        .color(tokens::INK_PRIMARY),
                    text(from_email)
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
                text(provider_label)
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font)
                    .color(tokens::INK_MUTED),
            ]
            .align_y(Alignment::Center)
            .width(Fill);

            accounts_col = accounts_col.push(acct_row).push(hairline_rule());
        }

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_6);
        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }
        let body = body.push(accounts_col).width(Fill);

        scrollable(
            container(body).width(Fill).padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x,
            }),
        )
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn view_error_banner(&self) -> Option<Element<'_, Message>> {
        let error_text = self.error_banner.as_ref()?;
        Some(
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
            .into(),
        )
    }
}

fn account_monogram(display_name: &str) -> String {
    display_name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| String::from("M"))
}

fn account_badge(account: &AccountSummary) -> Element<'_, Message> {
    let initial = account_monogram(&account.display_name);
    let dot = container(
        text(initial)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::FONT_SANS_SEMI_BOLD)
            .color(tokens::ON_PRIMARY),
    )
    .width(tokens::AVATAR_DOT_SIZE)
    .height(tokens::AVATAR_DOT_SIZE)
    .center_x(tokens::AVATAR_DOT_SIZE)
    .center_y(tokens::AVATAR_DOT_SIZE)
    .style(|_theme| container::Style {
        background: Some(Background::Color(tokens::PRIMARY)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_FULL.into(),
        },
        ..container::Style::default()
    });

    row![
        dot,
        text(account.display_name.as_str())
            .size(tokens::LABEL_LG.size)
            .line_height(tokens::LABEL_LG.line_height)
            .font(tokens::LABEL_LG.font)
            .color(tokens::INK_PRIMARY),
    ]
    .spacing(tokens::SPACE_2)
    .align_y(Alignment::Center)
    .into()
}

fn field_label<'a>(label: &'static str) -> Element<'a, Message> {
    text(label)
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_SECONDARY)
        .into()
}

fn tls_mode_row<'a>(
    current: TlsMode,
    disabled: bool,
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
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| preset_button_style(active, status))
        .on_press_maybe((!disabled).then(|| on_select(mode)));
        r = r.push(btn);
    }
    column![field_label("TLS"), r]
        .spacing(tokens::SPACE_1)
        .width(Fill)
        .into()
}

fn hairline_rule<'a>() -> Element<'a, Message> {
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

fn tooltip_container_style() -> container::Style {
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

fn preset_button_style(selected: bool, status: button::Status) -> button::Style {
    let background = if selected {
        Some(Background::Color(tokens::PRIMARY_SOFT))
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(Background::Color(tokens::SURFACE_WELL))
    } else {
        Some(Background::Color(tokens::CANVAS))
    };

    let (border_color, border_width, text_color) = if selected {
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

fn primary_pill_style(status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed | button::Status::Disabled => {
            tokens::PRIMARY_STRONG
        }
        button::Status::Active => tokens::PRIMARY,
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color: tokens::ON_PRIMARY,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn icon_button_style(status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };

    button::Style {
        background,
        text_color: tokens::INK_PRIMARY,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn disclosure_button_style(status: button::Status) -> button::Style {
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

fn input_style(status: text_input::Status) -> text_input::Style {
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

async fn shutdown_core(core: Arc<CoreHandle>) -> Result<(), String> {
    core.shutdown().await.map_err(|err| err.to_string())
}

struct CoreSubKey(Arc<CoreHandle>);

impl PartialEq for CoreSubKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CoreSubKey {}

impl Hash for CoreSubKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

fn core_event_stream(key: &CoreSubKey) -> impl Stream<Item = Message> + use<> {
    let core = Arc::clone(&key.0);
    stream::channel(32, async move |mut output| {
        let mut control_rx = core.take_control_receiver().await;
        let mut refresh_rx = core.subscribe_refresh();

        loop {
            tokio::select! {
                ctrl = async {
                    match control_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<CoreEvent>>().await,
                    }
                } => {
                    match ctrl {
                        Some(ev) => {
                            if output.send(Message::CoreControl(ev)).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            control_rx = None;
                        }
                    }
                }
                refresh = refresh_rx.recv() => {
                    match refresh {
                        Ok(sig) => {
                            if output.send(Message::CoreRefresh(sig)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if output
                                .send(Message::CoreRefresh(RefreshSignal::SnapshotChanged))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use iced::futures::StreamExt;
    use iced_runtime::{Action, task, window as runtime_window};
    use mail_core::credentials::{InMemoryCredentialStore, SecretString};
    use mail_core::domain::{
        AccountId, AccountSummary, AppSettings, AppSnapshot, EnvelopeFromMode, ProviderKind,
        SyncInterval, TlsMode,
    };
    use mail_core::error::CoreError;
    use mail_core::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use mail_core::presets::ICLOUD_RULE4_HINT;
    use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};
    use mail_core::storage_paths::AppPaths;

    use super::{ActiveSurface, AppState, CoreSubKey, Message, account_monogram, core_event_stream};

    struct MockImap(Result<(), CoreError>);

    impl ImapBackend for MockImap {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            let res = self.0.clone();
            Box::pin(async move { res })
        }
    }

    struct MockSmtp(Result<(), CoreError>);

    impl SmtpBackend for MockSmtp {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            let res = self.0.clone();
            Box::pin(async move { res })
        }
    }

    async fn boot_test_core(
        label: &str,
        imap: Result<(), CoreError>,
        smtp: Result<(), CoreError>,
    ) -> (std::path::PathBuf, AppPaths, Arc<InMemoryCredentialStore>, Arc<CoreHandle>) {
        let root = std::env::temp_dir().join(format!("m41l-app-{label}-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                Arc::new(MockImap(imap)),
                Arc::new(MockSmtp(smtp)),
            )
            .await
            .expect("boot isolated test core"),
        );
        (root, paths, creds, core)
    }

    async fn drive_single_task(task_val: iced::Task<Message>) -> Action<Message> {
        let mut stream = task::into_stream(task_val).expect("task must produce stream");
        stream.next().await.expect("task stream must yield action")
    }

    fn dummy_account() -> AccountSummary {
        AccountSummary {
            account_id: AccountId::new_v7(),
            display_name: String::from("Personal"),
            provider_kind: ProviderKind::ICloud,
            imap_host: String::from("imap.mail.me.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("user"),
            smtp_host: String::from("smtp.mail.me.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("user@icloud.com"),
            auto_saves_sent: true,
            envelope_from_mode: EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
            sender_identities: Vec::new(),
        }
    }

    #[tokio::test]
    async fn app_state_selects_sign_in_when_empty_and_mailbox_when_account_present() {
        let (root, paths, _creds, core) = boot_test_core("boot", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");

        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert!(state.view_error_banner().is_none());

        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 1,
                },
                accounts: vec![dummy_account()],
            }),
        ));
        assert_eq!(state.surface, ActiveSurface::MailboxList);

        let _ = state.update(Message::WindowResized(iced::Size::new(720.0, 540.0)));
        assert_eq!(state.window_width, 720.0);

        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Err(String::from("io error")),
        ));
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));
        assert!(state.view_error_banner().is_some());

        // Preferences also renders the error banner without hiding storage errors.
        let _ = state.update(Message::OpenPreferences);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        drop(state.view());
        assert!(state.view_error_banner().is_some());

        std::fs::write(paths.tmp_dir().join("pending.tmp"), b"x").expect("write tmp");
        let win_id = iced::window::Id::unique();
        let close_req_task = state.update(Message::CloseRequested(win_id));
        assert!(state.shutting_down);
        assert_eq!(close_req_task.units(), 1);

        assert_eq!(
            state.update(Message::CoreControl(CoreEvent::SnapshotReady)).units(),
            0
        );
        assert_eq!(
            state
                .update(Message::CoreRefresh(RefreshSignal::SnapshotChanged))
                .units(),
            0
        );
        assert_eq!(state.update(Message::CloseRequested(win_id)).units(), 0);
        assert_eq!(
            state
                .update(Message::SnapshotLoaded(
                    state.snapshot_seq,
                    Err(String::from("ignored")),
                ))
                .units(),
            0
        );

        // Post-CloseRequested guards suppress ConnectSubmitted and AddAccountCompleted tasks/banner writes.
        state.sign_in.connecting = false;
        assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);
        assert!(!state.sign_in.connecting);

        state.sign_in.connecting = true;
        assert_eq!(
            state
                .update(Message::AddAccountCompleted(Ok(dummy_account())))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);

        state.sign_in.connecting = true;
        assert_eq!(
            state
                .update(Message::AddAccountCompleted(Err(String::from("ignored-err"))))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));

        let shutdown_msg = match drive_single_task(close_req_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected ShutdownCompleted output, got {other:?}"),
        };
        assert!(matches!(
            shutdown_msg,
            Message::ShutdownCompleted(id, Ok(())) if id == win_id
        ));
        assert!(!paths.tmp_dir().join("pending.tmp").exists());

        let close_window_task = state.update(shutdown_msg);
        assert_eq!(close_window_task.units(), 1);
        match drive_single_task(close_window_task).await {
            Action::Window(runtime_window::Action::Close(id)) => assert_eq!(id, win_id),
            other => panic!("expected window close action, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sign_in_presets_servers_disclosure_busy_guard_and_happy_path_transition() {
        let (root, _paths, creds, core) = boot_test_core("sign-in-ok", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        // Defaults to iCloud with Rule 4 hint.
        assert_eq!(state.sign_in.provider, ProviderKind::ICloud);
        assert_eq!(state.sign_in.active_hint(), Some(ICLOUD_RULE4_HINT));
        assert_eq!(state.sign_in.imap_host, "imap.mail.me.com");
        assert_eq!(state.sign_in.smtp_port, "587");

        // Switch through Fastmail, Gmail, Custom, and back to iCloud.
        let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
        assert_eq!(state.sign_in.imap_host, "imap.fastmail.com");
        assert_eq!(state.sign_in.smtp_port, "465");
        assert_eq!(state.sign_in.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(state.sign_in.active_hint(), None);

        let _ = state.update(Message::SelectPreset(ProviderKind::Gmail));
        assert_eq!(state.sign_in.imap_host, "imap.gmail.com");
        assert_eq!(state.sign_in.smtp_port, "587");
        assert_eq!(state.sign_in.active_hint(), None);

        let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
        assert_eq!(state.sign_in.imap_host, "");
        assert_eq!(state.sign_in.smtp_host, "");
        assert_eq!(state.sign_in.imap_port, "993");
        assert_eq!(state.sign_in.smtp_port, "587");

        let _ = state.update(Message::SelectPreset(ProviderKind::ICloud));
        let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("abcd-efgh-ijkl-mnop")));
        let _ = state.update(Message::DisplayNameChanged(String::from("M41")));
        let _ = state.update(Message::FromEmailChanged(String::from("hello@m41domain.example")));
        let _ = state.update(Message::ToggleServers);
        assert!(state.sign_in.servers_expanded);
        let _ = state.update(Message::ImapUsernameChanged(String::from("alice")));
        assert_eq!(state.sign_in.imap_username, "alice");
        assert_eq!(state.sign_in.smtp_username, "alice@icloud.com");

        // Start an earlier empty snapshot reload before Connect completes to test stale-snapshot rejection.
        let stale_reload_task = state.update(Message::CoreControl(CoreEvent::SnapshotReady));
        let stale_snap_msg = match drive_single_task(stale_reload_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };

        // Submit Connect -> enters busy state; duplicate submit is ignored.
        let submit_task = state.update(Message::ConnectSubmitted);
        assert!(state.sign_in.connecting);
        assert_eq!(submit_task.units(), 1);
        assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);

        let completed_msg = match drive_single_task(submit_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        assert!(matches!(completed_msg, Message::AddAccountCompleted(Ok(_))));

        // AddAccountCompleted(Ok) immediately transitions to MailboxList and resets SignInForm before reload finishes.
        let reload_task = state.update(completed_msg);
        assert_eq!(state.surface, ActiveSurface::MailboxList);
        assert!(!state.sign_in.connecting);
        assert!(state.sign_in.password.expose_secret().is_empty());
        assert!(state.sign_in.email.is_empty());
        assert_eq!(creds.len(), 2);
        assert_eq!(
            state.active_account().expect("immediate active account").display_name,
            "M41"
        );

        // Stale empty snapshot from before AddAccountCompleted must NOT overwrite accounts or bounce to SignIn.
        let _ = state.update(stale_snap_msg);
        assert_eq!(state.surface, ActiveSurface::MailboxList);
        assert_eq!(state.snapshot.accounts.len(), 1);

        let snap_msg = match drive_single_task(reload_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap_msg);
        assert_eq!(state.surface, ActiveSurface::MailboxList);
        let active = state.active_account().expect("active account");
        assert_eq!(active.display_name, "M41");
        assert_eq!(account_monogram(&active.display_name), "M");

        // Navigate to Preferences and back to Inbox cleanly.
        let _ = state.update(Message::OpenPreferences);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        let _ = state.update(Message::BackToInbox);
        assert_eq!(state.surface, ActiveSurface::MailboxList);

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sign_in_failure_shows_inline_banner_and_preserves_entered_fields() {
        let auth_err = CoreError::AuthRejected {
            host: String::from("imap.mail.me.com"),
            port: 993,
        };
        let (root, _paths, creds, core) =
            boot_test_core("sign-in-err", Err(auth_err), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("wrong-pass")));
        let _ = state.update(Message::DisplayNameChanged(String::from("M41")));
        let _ = state.update(Message::FromEmailChanged(String::from("hello@m41domain.example")));

        // Port 0 rejected before calling core, preserving fields.
        let _ = state.update(Message::ImapPortChanged(String::from("0")));
        let bad_port_task = state.update(Message::ConnectSubmitted);
        assert_eq!(bad_port_task.units(), 0);
        assert_eq!(state.error_banner.as_deref(), Some("Invalid IMAP port"));
        assert_eq!(state.sign_in.email, "alice@icloud.com");
        assert_eq!(state.sign_in.password.expose_secret(), "wrong-pass");

        // Restore valid port -> live auth rejection preserves all inputs and writes nothing.
        let _ = state.update(Message::ImapPortChanged(String::from("993")));
        let task_val = state.update(Message::ConnectSubmitted);
        let completed = match drive_single_task(task_val).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let _ = state.update(completed);

        assert!(!state.sign_in.connecting);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.error_banner.as_deref(),
            Some("Auth rejected: imap.mail.me.com:993")
        );
        assert_eq!(state.sign_in.email, "alice@icloud.com");
        assert_eq!(state.sign_in.password.expose_secret(), "wrong-pass");
        assert_eq!(state.sign_in.display_name, "M41");
        assert_eq!(state.sign_in.from_email, "hello@m41domain.example");
        assert!(creds.is_empty());
        assert!(core.snapshot().await.expect("snap").accounts.is_empty());

        // An empty SnapshotLoaded(Ok) arriving on SignIn must NOT wipe an active Sign In error banner.
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 2,
                },
                accounts: Vec::new(),
            }),
        ));
        assert_eq!(
            state.error_banner.as_deref(),
            Some("Auth rejected: imap.mail.me.com:993")
        );

        // Storage read failure banner on SignIn IS cleared once SnapshotLoaded(Ok) succeeds.
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Err(String::from("read fail")),
        ));
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 3,
                },
                accounts: Vec::new(),
            }),
        ));
        assert_eq!(state.error_banner, None);

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn active_account_preferences_retention_preset_field_preservation_servers_overrides_and_password_redaction()
    {
        // Message::PasswordChanged Debug must redact raw secret.
        let pw_msg = Message::PasswordChanged(SecretString::new("top-secret-pw"));
        let debug_str = format!("{pw_msg:?}");
        assert!(debug_str.contains("[REDACTED]"));
        assert!(!debug_str.contains("top-secret-pw"));

        let (root, _paths, _creds, core) = boot_test_core("edge-cases", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        // SelectPreset preserves filled user fields, and EmailChanged preserves non-whitespace custom overrides.
        let _ = state.update(Message::EmailChanged(String::from("alice@example.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("keep-pass")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Alice")));
        let _ = state.update(Message::FromEmailChanged(String::from("alice@custom.example")));

        // Whitespace-only username input must NOT lock in a custom override.
        let _ = state.update(Message::ImapUsernameChanged(String::from("   ")));
        let _ = state.update(Message::SmtpUsernameChanged(String::from("  ")));
        let _ = state.update(Message::EmailChanged(String::from("bob@example.com")));
        assert_eq!(state.sign_in.imap_username, "bob@example.com");
        assert_eq!(state.sign_in.smtp_username, "bob@example.com");

        // Real custom overrides survive subsequent EmailChanged and SelectPreset.
        let _ = state.update(Message::ImapUsernameChanged(String::from("imap-custom")));
        let _ = state.update(Message::SmtpUsernameChanged(String::from("smtp-custom")));
        let _ = state.update(Message::EmailChanged(String::from("carol@example.com")));
        assert_eq!(state.sign_in.imap_username, "imap-custom");
        assert_eq!(state.sign_in.smtp_username, "smtp-custom");

        let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
        assert_eq!(state.sign_in.email, "carol@example.com");
        assert_eq!(state.sign_in.password.expose_secret(), "keep-pass");
        assert_eq!(state.sign_in.display_name, "Alice");
        assert_eq!(state.sign_in.from_email, "alice@custom.example");

        // Customize all Servers fields and verify persisted values after Connect.
        let _ = state.update(Message::ImapHostChanged(String::from("imap.custom.test")));
        let _ = state.update(Message::ImapPortChanged(String::from("1993")));
        let _ = state.update(Message::ImapTlsModeSelected(TlsMode::RequiredStartTls));
        let _ = state.update(Message::SmtpHostChanged(String::from("smtp.custom.test")));
        let _ = state.update(Message::SmtpPortChanged(String::from("2465")));
        let _ = state.update(Message::SmtpTlsModeSelected(TlsMode::ImplicitTls));

        let submit_task = state.update(Message::ConnectSubmitted);
        let completed = match drive_single_task(submit_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let reload_task = state.update(completed);
        let snap_msg = match drive_single_task(reload_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap_msg);

        let persisted = state.active_account().expect("persisted account");
        assert_eq!(persisted.imap_host, "imap.custom.test");
        assert_eq!(persisted.imap_port, 1993);
        assert_eq!(persisted.imap_tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(persisted.imap_username, "imap-custom");
        assert_eq!(persisted.smtp_host, "smtp.custom.test");
        assert_eq!(persisted.smtp_port, 2465);
        assert_eq!(persisted.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(persisted.smtp_username, "smtp-custom");

        // active_account resolution with 2 accounts: default -> 2nd, None -> 1st, unknown -> 1st.
        let acct1 = dummy_account();
        let mut acct2 = dummy_account();
        acct2.display_name = String::from("Work");

        let _ = state.update(Message::OpenPreferences);
        assert_eq!(state.surface, ActiveSurface::Preferences);

        // SnapshotLoaded(Ok) with non-empty accounts preserves ActiveSurface::Preferences.
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: Some(acct2.account_id.clone()),
                    updated_at_ms: 10,
                },
                accounts: vec![acct1.clone(), acct2.clone()],
            }),
        ));
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert_eq!(
            state.active_account().expect("2nd account").account_id,
            acct2.account_id
        );

        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 11,
                },
                accounts: vec![acct1.clone(), acct2.clone()],
            }),
        ));
        assert_eq!(
            state.active_account().expect("fallback to 1st").account_id,
            acct1.account_id
        );

        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: Some(AccountId::new_v7()),
                    updated_at_ms: 12,
                },
                accounts: vec![acct1.clone(), acct2],
            }),
        ));
        assert_eq!(
            state.active_account().expect("unknown default falls back to 1st").account_id,
            acct1.account_id
        );

        // SnapshotLoaded(Ok) with empty accounts switches from Preferences back to SignIn.
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 13,
                },
                accounts: Vec::new(),
            }),
        ));
        assert_eq!(state.surface, ActiveSurface::SignIn);

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn core_event_stream_delivers_control_refresh_and_lagged_coalescing() {
        let (root, _paths, _creds, core) = boot_test_core("stream", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        let mut event_stream = Box::pin(core_event_stream(&CoreSubKey(Arc::clone(&core))));

        let first = event_stream.next().await.expect("initial control event");
        assert!(matches!(first, Message::CoreControl(CoreEvent::SnapshotReady)));
        let reload_task = state.update(first);
        let loaded_msg = match drive_single_task(reload_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(loaded_msg, Message::SnapshotLoaded(_, Ok(_))));
        let _ = state.update(loaded_msg);

        core.notify_refresh(RefreshSignal::SnapshotChanged);
        let second = event_stream.next().await.expect("refresh event");
        assert!(matches!(second, Message::CoreRefresh(RefreshSignal::SnapshotChanged)));
        let refresh_task = state.update(second);
        let refresh_loaded = match drive_single_task(refresh_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(refresh_loaded, Message::SnapshotLoaded(_, Ok(_))));

        for _ in 0..80 {
            core.notify_refresh(RefreshSignal::SnapshotChanged);
        }
        let lagged = event_stream.next().await.expect("coalesced lagged refresh");
        assert!(matches!(lagged, Message::CoreRefresh(RefreshSignal::SnapshotChanged)));
        let lagged_task = state.update(lagged);
        let lagged_loaded = match drive_single_task(lagged_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(lagged_loaded, Message::SnapshotLoaded(_, Ok(_))));

        drop(event_stream);
        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
