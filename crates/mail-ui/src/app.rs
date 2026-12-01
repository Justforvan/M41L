//! MVU application state, `CoreHandle` event subscriptions, Light Calm surfaces, and shutdown hook.

use std::collections::{HashMap, HashSet};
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
use mail_core::domain::{
    AccountId, AccountPreferenceUpdate, AccountSummary, AddAccountRequest, AppSnapshot,
    ProviderKind, SenderIdentityId, TlsMode, UpdateAccountConnectionRequest,
    validate_sender_identity_input,
};
use mail_core::error::CoreError;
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

/// Distinguishes initial/additional account onboarding from editing an existing account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInMode {
    Add { return_to_preferences: bool },
    Edit { account_id: AccountId },
}

/// Inline connection test status displayed per account row in Mailbox Preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRowStatus {
    Connected,
    Error(String),
}

/// Inline per-account draft state for adding or mutating decoupled Sender Identities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityDraft {
    pub display_name: String,
    pub email_address: String,
    pub error: Option<String>,
    pub busy: bool,
}

/// Formats `CoreError` into terse Rule 4 user-facing copy without leaking internal IDs.
pub(crate) fn format_user_error(err: &CoreError) -> String {
    match err {
        CoreError::MissingCredentials { .. } => String::from("Missing credentials"),
        other => other.to_string(),
    }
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

    /// Returns `true` when editing an existing account connection.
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

    /// Builds an `UpdateAccountConnectionRequest` in edit mode (blank password -> `None`).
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

/// Root Iced MVU application state.
pub struct AppState {
    core: Arc<CoreHandle>,
    snapshot: AppSnapshot,
    surface: ActiveSurface,
    sign_in: SignInForm,
    sign_in_seq: u64,
    error_banner: Option<String>,
    snapshot_seq: u64,
    shutting_down: bool,
    window_width: f32,
    test_seq: HashMap<AccountId, u64>,
    testing_accounts: HashMap<AccountId, u64>,
    account_statuses: HashMap<AccountId, AccountRowStatus>,
    expanded_identities: HashSet<AccountId>,
    identity_drafts: HashMap<AccountId, IdentityDraft>,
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
    CancelSignIn,
    AddAccountCompleted(u64, Result<AccountSummary, String>),
    UpdateAccountCompleted(u64, Result<AccountSummary, String>),
    OpenPreferences,
    BackToInbox,
    OpenAddAccount,
    OpenEditAccount(AccountId),
    TestAccountConnection(AccountId),
    TestAccountConnectionCompleted(AccountId, u64, Result<(), String>),
    ToggleIdentities(AccountId),
    IdentityDraftNameChanged(AccountId, String),
    IdentityDraftEmailChanged(AccountId, String),
    AddIdentitySubmitted(AccountId),
    SetDefaultIdentity(AccountId, SenderIdentityId),
    DeleteIdentity(AccountId, SenderIdentityId),
    AccountPreferenceUpdated(AccountId, bool, Result<AccountSummary, String>),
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
                sign_in_seq: 0,
                error_banner: None,
                snapshot_seq: 0,
                shutting_down: false,
                window_width: tokens::DEFAULT_WINDOW_WIDTH,
                test_seq: HashMap::new(),
                testing_accounts: HashMap::new(),
                account_statuses: HashMap::new(),
                expanded_identities: HashSet::new(),
                identity_drafts: HashMap::new(),
            },
            Task::none(),
        )
    }

    fn reset_sign_in(&mut self, form: SignInForm) {
        self.sign_in_seq = self.sign_in_seq.wrapping_add(1);
        self.sign_in = form;
    }

    fn next_test_seq(&mut self, account_id: &AccountId) -> u64 {
        let entry = self.test_seq.entry(account_id.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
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
            Message::CoreControl(CoreEvent::AccountUpdated(_)) => {
                // RefreshSignal::SnapshotChanged handles UI reloads; AccountUpdated targets sync workers.
                Task::none()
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
                let was_empty = self.snapshot.accounts.is_empty();
                let in_initial_onboarding = self.surface == ActiveSurface::SignIn
                    && matches!(
                        self.sign_in.mode,
                        SignInMode::Add {
                            return_to_preferences: false
                        }
                    );
                let editing_missing = match &self.sign_in.mode {
                    SignInMode::Edit { account_id } if self.surface == ActiveSurface::SignIn => {
                        !snapshot.accounts.iter().any(|a| &a.account_id == account_id)
                    }
                    _ => false,
                };

                let should_clear_banner = if snapshot.accounts.is_empty() {
                    !in_initial_onboarding
                        || self.error_banner.as_deref() == Some("Storage read failed")
                } else if self.surface == ActiveSurface::SignIn
                    && !in_initial_onboarding
                    && !editing_missing
                {
                    self.error_banner.as_deref() == Some("Storage read failed")
                } else {
                    true
                };

                if snapshot.accounts.is_empty() {
                    if self.surface != ActiveSurface::SignIn
                        || !matches!(
                            self.sign_in.mode,
                            SignInMode::Add {
                                return_to_preferences: false
                            }
                        )
                    {
                        self.reset_sign_in(SignInForm::new());
                    }
                    self.surface = ActiveSurface::SignIn;
                } else if in_initial_onboarding && was_empty {
                    self.reset_sign_in(SignInForm::new());
                    self.surface = ActiveSurface::MailboxList;
                } else if editing_missing {
                    self.reset_sign_in(SignInForm::new());
                    self.surface = ActiveSurface::Preferences;
                }

                let live_ids: HashSet<&AccountId> =
                    snapshot.accounts.iter().map(|a| &a.account_id).collect();
                self.testing_accounts.retain(|id, _| live_ids.contains(id));
                self.test_seq.retain(|id, _| live_ids.contains(id));
                self.account_statuses.retain(|id, _| live_ids.contains(id));
                self.expanded_identities.retain(|id| live_ids.contains(id));
                self.identity_drafts.retain(|id, _| live_ids.contains(id));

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
            Message::CancelSignIn => {
                if self.sign_in.connecting || self.snapshot.accounts.is_empty() {
                    return Task::none();
                }
                self.reset_sign_in(SignInForm::new());
                self.error_banner = None;
                self.surface = ActiveSurface::Preferences;
                Task::none()
            }
            Message::AddAccountCompleted(seq, Ok(summary)) => {
                if seq != self.sign_in_seq {
                    return Task::none();
                }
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
            Message::AddAccountCompleted(seq, Err(err_msg)) => {
                if seq != self.sign_in_seq {
                    return Task::none();
                }
                self.sign_in.connecting = false;
                if self.shutting_down {
                    return Task::none();
                }
                self.error_banner = Some(err_msg);
                Task::none()
            }
            Message::UpdateAccountCompleted(seq, Ok(summary)) => {
                if seq != self.sign_in_seq {
                    return Task::none();
                }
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
            Message::UpdateAccountCompleted(seq, Err(err_msg)) => {
                if seq != self.sign_in_seq {
                    return Task::none();
                }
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
            Message::OpenAddAccount => {
                if self.shutting_down || self.sign_in.connecting || self.snapshot.accounts.is_empty()
                {
                    return Task::none();
                }
                self.reset_sign_in(SignInForm::for_add_from_preferences());
                self.error_banner = None;
                self.surface = ActiveSurface::SignIn;
                Task::none()
            }
            Message::OpenEditAccount(account_id) => {
                if self.shutting_down || self.sign_in.connecting || self.snapshot.accounts.is_empty()
                {
                    return Task::none();
                }
                if let Some(form) = self
                    .snapshot
                    .accounts
                    .iter()
                    .find(|a| a.account_id == account_id)
                    .map(SignInForm::for_edit)
                {
                    self.reset_sign_in(form);
                    self.error_banner = None;
                    self.surface = ActiveSurface::SignIn;
                }
                Task::none()
            }
            Message::TestAccountConnection(account_id) => {
                if self.shutting_down || self.testing_accounts.contains_key(&account_id) {
                    return Task::none();
                }
                let seq = self.next_test_seq(&account_id);
                self.testing_accounts.insert(account_id.clone(), seq);
                self.account_statuses.remove(&account_id);
                let core = Arc::clone(&self.core);
                let acct_for_task = account_id.clone();
                Task::perform(
                    async move {
                        core.test_account_connection(&acct_for_task)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::TestAccountConnectionCompleted(account_id, seq, res),
                )
            }
            Message::TestAccountConnectionCompleted(account_id, seq, result) => {
                if self.test_seq.get(&account_id).copied() != Some(seq) {
                    return Task::none();
                }
                if self.testing_accounts.get(&account_id).copied() == Some(seq) {
                    self.testing_accounts.remove(&account_id);
                }
                if self.shutting_down {
                    return Task::none();
                }
                if self
                    .snapshot
                    .accounts
                    .iter()
                    .any(|a| a.account_id == account_id)
                {
                    let status = match result {
                        Ok(()) => AccountRowStatus::Connected,
                        Err(err) => AccountRowStatus::Error(err),
                    };
                    self.account_statuses.insert(account_id, status);
                }
                Task::none()
            }
            Message::ToggleIdentities(account_id) => {
                if !self.expanded_identities.remove(&account_id) {
                    self.expanded_identities.insert(account_id);
                }
                Task::none()
            }
            Message::IdentityDraftNameChanged(account_id, val) => {
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.display_name = val;
                }
                Task::none()
            }
            Message::IdentityDraftEmailChanged(account_id, val) => {
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.email_address = val;
                }
                Task::none()
            }
            Message::AddIdentitySubmitted(account_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                let draft = self.identity_drafts.entry(account_id.clone()).or_default();
                if draft.busy {
                    return Task::none();
                }
                if let Err(err) =
                    validate_sender_identity_input(&draft.display_name, &draft.email_address)
                {
                    draft.error = Some(format_user_error(&err));
                    return Task::none();
                }
                draft.busy = true;
                draft.error = None;
                let update = AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: draft.display_name.clone(),
                    email_address: draft.email_address.clone(),
                };
                let core = Arc::clone(&self.core);
                let acct_for_task = account_id.clone();
                Task::perform(
                    async move {
                        core.update_account_preferences(&acct_for_task, update)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::AccountPreferenceUpdated(account_id, true, res),
                )
            }
            Message::SetDefaultIdentity(account_id, identity_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                let draft = self.identity_drafts.entry(account_id.clone()).or_default();
                if draft.busy {
                    return Task::none();
                }
                draft.busy = true;
                draft.error = None;
                let update = AccountPreferenceUpdate::SetDefaultSenderIdentity { identity_id };
                let core = Arc::clone(&self.core);
                let acct_for_task = account_id.clone();
                Task::perform(
                    async move {
                        core.update_account_preferences(&acct_for_task, update)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::AccountPreferenceUpdated(account_id, false, res),
                )
            }
            Message::DeleteIdentity(account_id, identity_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                let draft = self.identity_drafts.entry(account_id.clone()).or_default();
                if draft.busy {
                    return Task::none();
                }
                draft.busy = true;
                draft.error = None;
                let update = AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id,
                    promote_default_to: None,
                };
                let core = Arc::clone(&self.core);
                let acct_for_task = account_id.clone();
                Task::perform(
                    async move {
                        core.update_account_preferences(&acct_for_task, update)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::AccountPreferenceUpdated(account_id, false, res),
                )
            }
            Message::AccountPreferenceUpdated(account_id, clear_draft, result) => {
                if let Some(draft) = self.identity_drafts.get_mut(&account_id) {
                    draft.busy = false;
                }
                if self.shutting_down {
                    return Task::none();
                }
                match result {
                    Ok(summary) => {
                        if let Some(slot) = self
                            .snapshot
                            .accounts
                            .iter_mut()
                            .find(|acct| acct.account_id == summary.account_id)
                        {
                            *slot = summary;
                        }
                        if clear_draft
                            && let Some(draft) = self.identity_drafts.get_mut(&account_id)
                        {
                            draft.display_name.clear();
                            draft.email_address.clear();
                            draft.error = None;
                        }
                        self.reload_snapshot_task()
                    }
                    Err(err_msg) => {
                        if self
                            .snapshot
                            .accounts
                            .iter()
                            .any(|a| a.account_id == account_id)
                        {
                            self.identity_drafts.entry(account_id).or_default().error =
                                Some(err_msg);
                        }
                        Task::none()
                    }
                }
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
            let back_btn = tooltip(
                button(
                    container(icons::icon(
                        icons::IconKind::Back,
                        icons::ICON_SIZE,
                        if self.sign_in.connecting {
                            tokens::INK_MUTED
                        } else {
                            tokens::INK_PRIMARY
                        },
                    ))
                    .width(Fill)
                    .height(Fill)
                    .center_x(Fill)
                    .center_y(Fill),
                )
                .width(icon_btn_size)
                .height(icon_btn_size)
                .style(|_theme, status| icon_button_style(false, status))
                .on_press_maybe((!self.sign_in.connecting).then_some(Message::CancelSignIn)),
                tooltip_label("Back"),
                tooltip::Position::Bottom,
            )
            .style(|_theme| tooltip_container_style());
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
            .style(|_theme, status| icon_button_style(false, status))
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
            .style(|_theme, status| icon_button_style(false, status))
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

        let add_account_btn = tooltip(
            button(
                container(icons::icon(
                    icons::IconKind::Add,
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
            .style(|_theme, status| icon_button_style(false, status))
            .on_press(Message::OpenAddAccount),
            tooltip_label("Add account"),
            tooltip::Position::Bottom,
        )
        .style(|_theme| tooltip_container_style());

        let accounts_header = row![
            text("Accounts")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
            add_account_btn,
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        let mut accounts_col = column![accounts_header, hairline_rule()]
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
            let is_testing = self.testing_accounts.contains_key(&acct.account_id);
            let is_expanded = self.expanded_identities.contains(&acct.account_id);

            let test_btn = tooltip(
                button(
                    container(icons::icon(
                        icons::IconKind::Test,
                        icons::ICON_SIZE,
                        if is_testing {
                            tokens::INK_MUTED
                        } else {
                            tokens::INK_PRIMARY
                        },
                    ))
                    .width(Fill)
                    .height(Fill)
                    .center_x(Fill)
                    .center_y(Fill),
                )
                .width(icon_btn_size)
                .height(icon_btn_size)
                .style(|_theme, status| icon_button_style(false, status))
                .on_press_maybe(
                    (!is_testing)
                        .then(|| Message::TestAccountConnection(acct.account_id.clone())),
                ),
                tooltip_label("Test"),
                tooltip::Position::Bottom,
            )
            .style(|_theme| tooltip_container_style());

            let edit_btn = button(
                text("Edit")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| secondary_button_style(status))
            .on_press(Message::OpenEditAccount(acct.account_id.clone()));

            let identities_btn = tooltip(
                button(
                    container(icons::icon(
                        icons::IconKind::Identities,
                        icons::ICON_SIZE,
                        if is_expanded {
                            tokens::PRIMARY_STRONG
                        } else {
                            tokens::INK_PRIMARY
                        },
                    ))
                    .width(Fill)
                    .height(Fill)
                    .center_x(Fill)
                    .center_y(Fill),
                )
                .width(icon_btn_size)
                .height(icon_btn_size)
                .style(move |_theme, status| icon_button_style(is_expanded, status))
                .on_press(Message::ToggleIdentities(acct.account_id.clone())),
                tooltip_label("Identities"),
                tooltip::Position::Bottom,
            )
            .style(|_theme| tooltip_container_style());

            let acct_row = row![
                column![
                    row![
                        text(acct.display_name.as_str())
                            .size(tokens::LABEL_LG.size)
                            .line_height(tokens::LABEL_LG.line_height)
                            .font(tokens::LABEL_LG.font)
                            .color(tokens::INK_PRIMARY),
                        text(provider_label)
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::INK_MUTED),
                    ]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
                    text(from_email)
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
                row![test_btn, edit_btn, identities_btn]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
            ]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill);

            let mut row_block = column![acct_row].spacing(tokens::SPACE_2).width(Fill);

            if is_testing {
                row_block = row_block.push(
                    text("Testing...")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_MUTED),
                );
            } else if let Some(status) = self.account_statuses.get(&acct.account_id) {
                let status_view = match status {
                    AccountRowStatus::Connected => inline_status_strip(
                        icons::IconKind::Check,
                        "Connected",
                        tokens::SUCCESS,
                        tokens::SUCCESS_SOFT,
                    ),
                    AccountRowStatus::Error(err_msg) => inline_status_strip(
                        icons::IconKind::Alert,
                        err_msg.as_str(),
                        tokens::DANGER,
                        tokens::DANGER_SOFT,
                    ),
                };
                row_block = row_block.push(status_view);
            }

            if is_expanded {
                row_block = row_block.push(self.view_identities_disclosure(acct, icon_btn_size));
            }

            accounts_col = accounts_col.push(row_block).push(hairline_rule());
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

    fn view_identities_disclosure<'a>(
        &'a self,
        acct: &'a AccountSummary,
        icon_btn_size: f32,
    ) -> Element<'a, Message> {
        let draft = self.identity_drafts.get(&acct.account_id);
        let draft_name = draft.map(|d| d.display_name.as_str()).unwrap_or("");
        let draft_email = draft.map(|d| d.email_address.as_str()).unwrap_or("");
        let draft_error = draft.and_then(|d| d.error.as_deref());
        let draft_busy = draft.is_some_and(|d| d.busy);

        let mut disclosure = column![
            hairline_rule(),
            text("Identities")
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_MUTED),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        for ident in &acct.sender_identities {
            let mut ident_row = row![
                column![
                    text(ident.display_name.as_str())
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_PRIMARY),
                    text(ident.email_address.as_str())
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

            if ident.is_default {
                ident_row = ident_row.push(default_identity_badge());
            } else {
                let set_default_btn = button(
                    text("Set default")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font),
                )
                .padding(Padding {
                    top: tokens::SPACE_1,
                    bottom: tokens::SPACE_1,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(|_theme, status| secondary_button_style(status))
                .on_press_maybe((!draft_busy).then(|| {
                    Message::SetDefaultIdentity(
                        acct.account_id.clone(),
                        ident.identity_id.clone(),
                    )
                }));

                let delete_btn = tooltip(
                    button(
                        container(icons::icon(
                            icons::IconKind::Delete,
                            icons::ICON_SIZE_SM,
                            if draft_busy {
                                tokens::INK_MUTED
                            } else {
                                tokens::DANGER
                            },
                        ))
                        .width(Fill)
                        .height(Fill)
                        .center_x(Fill)
                        .center_y(Fill),
                    )
                    .width(icon_btn_size)
                    .height(icon_btn_size)
                    .style(|_theme, status| icon_button_style(false, status))
                    .on_press_maybe((!draft_busy).then(|| {
                        Message::DeleteIdentity(
                            acct.account_id.clone(),
                            ident.identity_id.clone(),
                        )
                    })),
                    tooltip_label("Delete"),
                    tooltip::Position::Bottom,
                )
                .style(|_theme| tooltip_container_style());

                ident_row = ident_row.push(
                    row![set_default_btn, delete_btn]
                        .spacing(tokens::SPACE_2)
                        .align_y(Alignment::Center),
                );
            }

            disclosure = disclosure.push(ident_row).push(hairline_rule());
        }

        if let Some(err_msg) = draft_error {
            disclosure = disclosure.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        let acct_id_name = acct.account_id.clone();
        let acct_id_email = acct.account_id.clone();
        let acct_id_submit_a = acct.account_id.clone();
        let acct_id_submit_b = acct.account_id.clone();
        let acct_id_btn = acct.account_id.clone();

        let mut name_input = text_input("", draft_name)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            name_input = name_input
                .on_input(move |val| Message::IdentityDraftNameChanged(acct_id_name.clone(), val))
                .on_submit(Message::AddIdentitySubmitted(acct_id_submit_a));
        }

        let mut email_input = text_input("alias@domain.example", draft_email)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            email_input = email_input
                .on_input(move |val| {
                    Message::IdentityDraftEmailChanged(acct_id_email.clone(), val)
                })
                .on_submit(Message::AddIdentitySubmitted(acct_id_submit_b));
        }

        let add_btn = button(
            container(
                text("Add")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .center_x(Fill)
            .center_y(Fill),
        )
        .height(tokens::INPUT_HEIGHT)
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_4,
            right: tokens::SPACE_4,
        })
        .style(|_theme, status| secondary_button_style(status))
        .on_press_maybe((!draft_busy).then(|| Message::AddIdentitySubmitted(acct_id_btn)));

        let add_row = row![
            column![field_label("Name"), name_input]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            column![field_label("From"), email_input]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            add_btn,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::End)
        .width(Fill);

        disclosure = disclosure.push(add_row);

        container(disclosure)
            .width(Fill)
            .padding(Padding {
                top: tokens::SPACE_1,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_6,
                right: 0.0,
            })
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

fn inline_status_strip<'a>(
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

fn default_identity_badge<'a>() -> Element<'a, Message> {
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

fn secondary_button_style(status: button::Status) -> button::Style {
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

fn icon_button_style(active: bool, status: button::Status) -> button::Style {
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

    use std::sync::Mutex as StdMutex;

    use iced::futures::StreamExt;
    use iced_runtime::{Action, task, window as runtime_window};
    use mail_core::credentials::{
        CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString,
    };
    use mail_core::domain::{
        AccountId, AccountSummary, AppSettings, AppSnapshot, EnvelopeFromMode, ProviderKind,
        SyncInterval, TlsMode,
    };
    use mail_core::error::CoreError;
    use mail_core::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use mail_core::presets::ICLOUD_RULE4_HINT;
    use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};
    use mail_core::storage_paths::AppPaths;

    use super::{
        AccountRowStatus, ActiveSurface, AppState, CoreSubKey, Message, SignInMode,
        account_monogram, core_event_stream, format_user_error,
    };

    struct MockImap(StdMutex<Result<(), CoreError>>);

    impl MockImap {
        fn new(res: Result<(), CoreError>) -> Self {
            Self(StdMutex::new(res))
        }
        fn set(&self, res: Result<(), CoreError>) {
            *self.0.lock().expect("lock") = res;
        }
    }

    impl ImapBackend for MockImap {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            let res = self.0.lock().expect("lock").clone();
            Box::pin(async move { res })
        }
    }

    struct MockSmtp(StdMutex<Result<(), CoreError>>);

    impl MockSmtp {
        fn new(res: Result<(), CoreError>) -> Self {
            Self(StdMutex::new(res))
        }
        fn set(&self, res: Result<(), CoreError>) {
            *self.0.lock().expect("lock") = res;
        }
    }

    impl SmtpBackend for MockSmtp {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            let res = self.0.lock().expect("lock").clone();
            Box::pin(async move { res })
        }
    }

    async fn boot_test_core(
        label: &str,
        imap: Result<(), CoreError>,
        smtp: Result<(), CoreError>,
    ) -> (std::path::PathBuf, AppPaths, Arc<InMemoryCredentialStore>, Arc<CoreHandle>) {
        let (root, paths, creds, _imap, _smtp, core) =
            boot_controllable_test_core(label, imap, smtp).await;
        (root, paths, creds, core)
    }

    async fn boot_controllable_test_core(
        label: &str,
        imap: Result<(), CoreError>,
        smtp: Result<(), CoreError>,
    ) -> (
        std::path::PathBuf,
        AppPaths,
        Arc<InMemoryCredentialStore>,
        Arc<MockImap>,
        Arc<MockSmtp>,
        Arc<CoreHandle>,
    ) {
        let root = std::env::temp_dir().join(format!("m41l-app-{label}-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let creds = Arc::new(InMemoryCredentialStore::new());
        let imap_stub = Arc::new(MockImap::new(imap));
        let smtp_stub = Arc::new(MockSmtp::new(smtp));
        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths.clone(),
                creds.clone(),
                imap_stub.clone(),
                smtp_stub.clone(),
            )
            .await
            .expect("boot isolated test core"),
        );
        (root, paths, creds, imap_stub, smtp_stub, core)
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
        let cur_seq = state.sign_in_seq;
        assert_eq!(
            state
                .update(Message::AddAccountCompleted(cur_seq, Ok(dummy_account())))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);

        state.sign_in.connecting = true;
        assert_eq!(
            state
                .update(Message::AddAccountCompleted(
                    cur_seq,
                    Err(String::from("ignored-err")),
                ))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));

        // Post-CloseRequested guards suppress Preferences, Edit, Test, and Identity handlers.
        let existing_acct = state.snapshot.accounts[0].account_id.clone();
        let existing_ident = mail_core::domain::SenderIdentityId::new_v7();
        let surface_before = state.surface;
        assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
        assert_eq!(
            state
                .update(Message::OpenEditAccount(existing_acct.clone()))
                .units(),
            0
        );
        assert_eq!(state.surface, surface_before);

        assert_eq!(
            state
                .update(Message::TestAccountConnection(existing_acct.clone()))
                .units(),
            0
        );
        assert!(state.testing_accounts.is_empty());
        assert_eq!(
            state
                .update(Message::AddIdentitySubmitted(existing_acct.clone()))
                .units(),
            0
        );
        assert_eq!(
            state
                .update(Message::SetDefaultIdentity(
                    existing_acct.clone(),
                    existing_ident.clone(),
                ))
                .units(),
            0
        );
        assert_eq!(
            state
                .update(Message::DeleteIdentity(
                    existing_acct.clone(),
                    existing_ident,
                ))
                .units(),
            0
        );

        state.sign_in.connecting = true;
        assert_eq!(
            state
                .update(Message::UpdateAccountCompleted(cur_seq, Ok(dummy_account())))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);

        state.sign_in.connecting = true;
        assert_eq!(
            state
                .update(Message::UpdateAccountCompleted(
                    cur_seq,
                    Err(String::from("ignored-edit-err")),
                ))
                .units(),
            0
        );
        assert!(!state.sign_in.connecting);
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));

        let test_seq = state.next_test_seq(&existing_acct);
        state
            .testing_accounts
            .insert(existing_acct.clone(), test_seq);
        assert_eq!(
            state
                .update(Message::TestAccountConnectionCompleted(
                    existing_acct.clone(),
                    test_seq,
                    Ok(()),
                ))
                .units(),
            0
        );
        assert!(!state.testing_accounts.contains_key(&existing_acct));
        assert!(state.account_statuses.get(&existing_acct).is_none());

        state.identity_drafts.entry(existing_acct.clone()).or_default().busy = true;
        assert_eq!(
            state
                .update(Message::AccountPreferenceUpdated(
                    existing_acct.clone(),
                    true,
                    Ok(dummy_account()),
                ))
                .units(),
            0
        );
        assert!(!state.identity_drafts.get(&existing_acct).expect("draft").busy);

        state.identity_drafts.entry(existing_acct.clone()).or_default().busy = true;
        assert_eq!(
            state
                .update(Message::AccountPreferenceUpdated(
                    existing_acct.clone(),
                    false,
                    Err(String::from("ignored-pref-err")),
                ))
                .units(),
            0
        );
        let shut_draft = state.identity_drafts.get(&existing_acct).expect("draft");
        assert!(!shut_draft.busy);
        assert!(shut_draft.error.is_none());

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
        assert!(matches!(completed_msg, Message::AddAccountCompleted(_, Ok(_))));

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

    #[tokio::test]
    async fn preferences_multi_account_add_test_edit_and_offline_identities_flow() {
        // format_user_error maps MissingCredentials to terse copy without internal UUIDs.
        assert_eq!(
            format_user_error(&CoreError::MissingCredentials {
                account_id: AccountId::new_v7()
            }),
            "Missing credentials"
        );
        assert_eq!(
            format_user_error(&CoreError::AuthRejected {
                host: String::from("imap.mail.me.com"),
                port: 993
            }),
            "Auth rejected: imap.mail.me.com:993"
        );

        let (root, _paths, creds, imap_stub, smtp_stub, core) =
            boot_controllable_test_core("prefs-flow", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        // 1) Initial zero-account onboarding adds first iCloud account.
        let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("app-pass-1")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
        let _ = state.update(Message::FromEmailChanged(String::from("hello@m41domain.example")));
        let _ = state.update(Message::ImapUsernameChanged(String::from("alice")));
        let add1_task = state.update(Message::ConnectSubmitted);
        let add1_done = match drive_single_task(add1_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let reload1 = state.update(add1_done);
        let snap1 = match drive_single_task(reload1).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap1);
        assert_eq!(state.surface, ActiveSurface::MailboxList);
        assert_eq!(state.snapshot.accounts.len(), 1);
        let acct1_id = state.snapshot.accounts[0].account_id.clone();

        // 2) Open Preferences -> `+` opens Add account -> background SnapshotLoaded keeps user on SignIn.
        let _ = state.update(Message::OpenPreferences);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        let _ = state.update(Message::OpenAddAccount);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.sign_in.mode,
            SignInMode::Add {
                return_to_preferences: true
            }
        );
        let _ = state.update(Message::DisplayNameChanged(String::from("Draft Work")));
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(state.snapshot.clone()),
        ));
        assert_eq!(
            state.surface,
            ActiveSurface::SignIn,
            "background snapshot refresh must not bounce out of Add account form"
        );
        assert_eq!(state.sign_in.display_name, "Draft Work");

        // Cancel returns to Preferences and resets SignInForm.
        let _ = state.update(Message::CancelSignIn);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert!(state.sign_in.display_name.is_empty());

        // Add second account (Fastmail) from Preferences -> returns directly to Preferences with 2 accounts.
        let _ = state.update(Message::OpenAddAccount);
        let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
        let _ = state.update(Message::EmailChanged(String::from("work@fastmail.example")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("fast-pass")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Work")));
        let _ = state.update(Message::FromEmailChanged(String::from("work@fastmail.example")));
        let add2_task = state.update(Message::ConnectSubmitted);
        let add2_done = match drive_single_task(add2_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let reload2 = state.update(add2_done);
        assert_eq!(
            state.surface,
            ActiveSurface::Preferences,
            "adding from Preferences must return to Preferences"
        );
        let snap2 = match drive_single_task(reload2).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap2);
        assert_eq!(state.snapshot.accounts.len(), 2);

        // 3) Test connection (`✓`): busy dedupe, Connected, Auth rejected, Missing credentials.
        let test_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
        assert!(state.testing_accounts.contains_key(&acct1_id));
        assert_eq!(
            state
                .update(Message::TestAccountConnection(acct1_id.clone()))
                .units(),
            0
        );
        let test_done = match drive_single_task(test_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected TestAccountConnectionCompleted, got {other:?}"),
        };
        let _ = state.update(test_done);
        assert!(!state.testing_accounts.contains_key(&acct1_id));
        assert_eq!(
            state.account_statuses.get(&acct1_id),
            Some(&AccountRowStatus::Connected)
        );

        imap_stub.set(Err(CoreError::AuthRejected {
            host: String::from("imap.mail.me.com"),
            port: 993,
        }));
        let test_auth_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
        let test_auth_done = match drive_single_task(test_auth_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected TestAccountConnectionCompleted, got {other:?}"),
        };
        let _ = state.update(test_auth_done);
        assert_eq!(
            state.account_statuses.get(&acct1_id),
            Some(&AccountRowStatus::Error(String::from(
                "Auth rejected: imap.mail.me.com:993"
            )))
        );

        imap_stub.set(Ok(()));
        creds
            .delete(&acct1_id, CredentialSlot::SmtpPass)
            .expect("delete smtp_pass");
        let test_missing_task = state.update(Message::TestAccountConnection(acct1_id.clone()));
        let test_missing_done = match drive_single_task(test_missing_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected TestAccountConnectionCompleted, got {other:?}"),
        };
        let _ = state.update(test_missing_done);
        assert_eq!(
            state.account_statuses.get(&acct1_id),
            Some(&AccountRowStatus::Error(String::from("Missing credentials")))
        );
        // Restore smtp_pass for subsequent blank-password edit test.
        creds
            .set(&acct1_id, CredentialSlot::SmtpPass, &SecretString::new("app-pass-1"))
            .expect("restore smtp_pass");

        // 4) Edit mode: prefilled fields, servers_expanded = true, blank password, SnapshotLoaded stays on Edit.
        let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.sign_in.mode,
            SignInMode::Edit {
                account_id: acct1_id.clone()
            }
        );
        assert!(state.sign_in.servers_expanded);
        assert!(state.sign_in.password.expose_secret().is_empty());
        assert_eq!(state.sign_in.display_name, "Personal");
        assert_eq!(state.sign_in.imap_username, "alice");
        assert_eq!(state.sign_in.smtp_username, "alice@icloud.com");
        drop(state.view());

        // Auth failure in edit mode shows banner and preserves entered fields even across SnapshotLoaded(Ok).
        let _ = state.update(Message::DisplayNameChanged(String::from("Personal Edited")));
        smtp_stub.set(Err(CoreError::AuthRejected {
            host: String::from("smtp.mail.me.com"),
            port: 587,
        }));
        let fail_edit_task = state.update(Message::ConnectSubmitted);
        let fail_edit_done = match drive_single_task(fail_edit_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let _ = state.update(fail_edit_done);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.error_banner.as_deref(),
            Some("Auth rejected: smtp.mail.me.com:587")
        );
        assert_eq!(state.sign_in.display_name, "Personal Edited");

        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(state.snapshot.clone()),
        ));
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.error_banner.as_deref(),
            Some("Auth rejected: smtp.mail.me.com:587")
        );
        assert_eq!(state.sign_in.display_name, "Personal Edited");

        // Blank-password Save with missing keyring slot formats Rule 4 "Missing credentials" without UUID.
        smtp_stub.set(Ok(()));
        creds
            .delete(&acct1_id, CredentialSlot::SmtpPass)
            .expect("delete smtp_pass for edit error check");
        let missing_edit_task = state.update(Message::ConnectSubmitted);
        let missing_edit_done = match drive_single_task(missing_edit_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let _ = state.update(missing_edit_done);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(state.error_banner.as_deref(), Some("Missing credentials"));
        creds
            .set(&acct1_id, CredentialSlot::SmtpPass, &SecretString::new("app-pass-1"))
            .expect("restore smtp_pass");

        // Blank-password Save succeeds, returns to Preferences, updates account, preserves sender_identities.
        let save_task = state.update(Message::ConnectSubmitted);
        let save_done = match drive_single_task(save_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let reload3 = state.update(save_done);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert!(state.account_statuses.get(&acct1_id).is_none());
        let snap3 = match drive_single_task(reload3).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap3);
        let acct1 = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct1_id)
            .expect("acct1");
        assert_eq!(acct1.display_name, "Personal Edited");
        assert_eq!(acct1.sender_identities.len(), 1);
        assert_eq!(acct1.sender_identities[0].email_address, "hello@m41domain.example");
        let orig_ident_id = acct1.sender_identities[0].identity_id.clone();

        // 5) Inline Identities disclosure (`👤+`) works 100% offline with failing network stubs.
        imap_stub.set(Err(CoreError::ConnectionFailed {
            host: String::from("offline"),
            port: 993,
            reason: "offline",
        }));
        smtp_stub.set(Err(CoreError::ConnectionFailed {
            host: String::from("offline"),
            port: 587,
            reason: "offline",
        }));

        let _ = state.update(Message::ToggleIdentities(acct1_id.clone()));
        assert!(state.expanded_identities.contains(&acct1_id));

        // Invalid From email rejected locally keeping draft fields.
        let _ = state.update(Message::IdentityDraftNameChanged(
            acct1_id.clone(),
            String::from("Support"),
        ));
        let _ = state.update(Message::IdentityDraftEmailChanged(
            acct1_id.clone(),
            String::from("invalid-email"),
        ));
        assert_eq!(
            state
                .update(Message::AddIdentitySubmitted(acct1_id.clone()))
                .units(),
            0
        );
        assert_eq!(
            state
                .identity_drafts
                .get(&acct1_id)
                .and_then(|d| d.error.as_deref()),
            Some("Invalid From email address")
        );

        // Valid custom-domain identity added offline and draft cleared.
        let _ = state.update(Message::IdentityDraftEmailChanged(
            acct1_id.clone(),
            String::from("support@m41domain.example"),
        ));
        let add_ident_task = state.update(Message::AddIdentitySubmitted(acct1_id.clone()));
        let add_ident_done = match drive_single_task(add_ident_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AccountPreferenceUpdated, got {other:?}"),
        };
        let reload4 = state.update(add_ident_done);
        let snap4 = match drive_single_task(reload4).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap4);
        assert!(
            state
                .identity_drafts
                .get(&acct1_id)
                .expect("draft")
                .email_address
                .is_empty()
        );
        let acct1_with_two = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct1_id)
            .expect("acct1");
        assert_eq!(acct1_with_two.sender_identities.len(), 2);
        let support_ident_id = acct1_with_two.sender_identities[1].identity_id.clone();

        // Render Preferences view at both compact (640px) and desktop (1040px) widths.
        let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));
        drop(state.view());
        let _ = state.update(Message::WindowResized(iced::Size::new(1040.0, 720.0)));
        drop(state.view());

        // Populate unsaved draft inputs; SetDefaultIdentity and DeleteIdentity must preserve them.
        let _ = state.update(Message::IdentityDraftNameChanged(
            acct1_id.clone(),
            String::from("Draft Keep"),
        ));
        let _ = state.update(Message::IdentityDraftEmailChanged(
            acct1_id.clone(),
            String::from("draft@m41domain.example"),
        ));

        // Switch default identity offline -> support becomes default while draft stays intact.
        let set_def_task = state.update(Message::SetDefaultIdentity(
            acct1_id.clone(),
            support_ident_id.clone(),
        ));
        let set_def_done = match drive_single_task(set_def_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AccountPreferenceUpdated, got {other:?}"),
        };
        let reload5 = state.update(set_def_done);
        let snap5 = match drive_single_task(reload5).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap5);
        let draft_after_default = state.identity_drafts.get(&acct1_id).expect("draft");
        assert_eq!(draft_after_default.display_name, "Draft Keep");
        assert_eq!(draft_after_default.email_address, "draft@m41domain.example");
        let acct1_switched = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct1_id)
            .expect("acct1");
        assert_eq!(acct1_switched.sender_identities[0].identity_id, support_ident_id);
        assert!(acct1_switched.sender_identities[0].is_default);

        // Delete now-non-default original identity offline while draft still stays intact.
        let del_ident_task = state.update(Message::DeleteIdentity(
            acct1_id.clone(),
            orig_ident_id,
        ));
        let del_ident_done = match drive_single_task(del_ident_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AccountPreferenceUpdated, got {other:?}"),
        };
        let reload6 = state.update(del_ident_done);
        let snap6 = match drive_single_task(reload6).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap6);
        let draft_after_del = state.identity_drafts.get(&acct1_id).expect("draft");
        assert_eq!(draft_after_del.display_name, "Draft Keep");
        assert_eq!(draft_after_del.email_address, "draft@m41domain.example");
        let acct1_final = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct1_id)
            .expect("acct1");
        assert_eq!(acct1_final.sender_identities.len(), 1);
        assert_eq!(acct1_final.sender_identities[0].identity_id, support_ident_id);
        assert!(acct1_final.sender_identities[0].is_default);

        // CoreEvent::AccountUpdated handled cleanly without panicking or bouncing surfaces.
        assert_eq!(
            state
                .update(Message::CoreControl(CoreEvent::AccountUpdated(acct1_id)))
                .units(),
            0
        );
        assert_eq!(state.surface, ActiveSurface::Preferences);

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stale_test_invalidation_sign_in_generation_guards_and_empty_or_busy_open_guards() {
        let (root, _paths, _creds, _imap, _smtp, core) =
            boot_controllable_test_core("seq-guards", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        // 1) OpenAddAccount / OpenEditAccount blocked when zero accounts exist.
        assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
        assert_eq!(
            state.sign_in.mode,
            SignInMode::Add {
                return_to_preferences: false
            }
        );
        assert_eq!(
            state.update(Message::OpenEditAccount(AccountId::new_v7())).units(),
            0
        );

        // 2) SnapshotLoaded(Ok) during initial onboarding resets SignInForm (clearing secret + connecting)
        //    and invalidates any in-flight AddAccountCompleted from the prior generation.
        let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("typed-secret")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
        let _ = state.update(Message::FromEmailChanged(String::from("hello@m41domain.example")));
        let inflight_add_task = state.update(Message::ConnectSubmitted);
        assert!(state.sign_in.connecting);
        let stale_add_seq = state.sign_in_seq;
        let inflight_add_msg = match drive_single_task(inflight_add_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };

        // Background SnapshotLoaded(Ok) arrives with the committed account before AddAccountCompleted lands.
        let db_snap = core.snapshot().await.expect("db snap");
        let acct_id = db_snap.accounts[0].account_id.clone();
        let _ = state.update(Message::SnapshotLoaded(state.snapshot_seq, Ok(db_snap)));
        assert_eq!(state.surface, ActiveSurface::MailboxList);
        assert!(!state.sign_in.connecting);
        assert!(state.sign_in.password.expose_secret().is_empty());
        assert!(state.sign_in.email.is_empty());
        assert_ne!(state.sign_in_seq, stale_add_seq);

        // Stale AddAccountCompleted (both Ok and Err) from prior generation must be ignored.
        let _ = state.update(Message::OpenPreferences);
        assert_eq!(state.update(inflight_add_msg).units(), 0);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert_eq!(
            state
                .update(Message::AddAccountCompleted(
                    stale_add_seq,
                    Err(String::from("stale-add-err")),
                ))
                .units(),
            0
        );
        assert!(state.error_banner.is_none());

        // 3) In-flight TestAccountConnection is invalidated when UpdateAccountCompleted(Ok) saves the account.
        let inflight_test_task = state.update(Message::TestAccountConnection(acct_id.clone()));
        assert!(state.testing_accounts.contains_key(&acct_id));
        let inflight_test_msg = match drive_single_task(inflight_test_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected TestAccountConnectionCompleted, got {other:?}"),
        };
        let stale_test_seq = match &inflight_test_msg {
            Message::TestAccountConnectionCompleted(_, seq, _) => *seq,
            other => panic!("unexpected msg {other:?}"),
        };

        // Open Edit and Save while the earlier TestAccountConnection is still in flight.
        let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
        let _ = state.update(Message::DisplayNameChanged(String::from("Updated")));
        let edit_task = state.update(Message::ConnectSubmitted);
        assert!(state.sign_in.connecting);

        // OpenAddAccount / OpenEditAccount blocked while sign_in.connecting is true.
        let busy_seq = state.sign_in_seq;
        assert_eq!(state.update(Message::OpenAddAccount).units(), 0);
        assert_eq!(
            state.update(Message::OpenEditAccount(acct_id.clone())).units(),
            0
        );
        assert_eq!(state.sign_in_seq, busy_seq);

        let edit_done = match drive_single_task(edit_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let reload_after_edit = state.update(edit_done);
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert!(
            !state.testing_accounts.contains_key(&acct_id),
            "UpdateAccountCompleted(Ok) must clear active Testing... state"
        );
        assert!(state.account_statuses.get(&acct_id).is_none());
        let snap_after_edit = match drive_single_task(reload_after_edit).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap_after_edit);

        // Pre-edit TestAccountConnectionCompleted (Ok or Err) must be ignored as stale.
        assert_eq!(state.update(inflight_test_msg).units(), 0);
        assert!(state.account_statuses.get(&acct_id).is_none());
        assert_eq!(
            state
                .update(Message::TestAccountConnectionCompleted(
                    acct_id.clone(),
                    stale_test_seq,
                    Err(String::from("Auth rejected: stale")),
                ))
                .units(),
            0
        );
        assert!(state.account_statuses.get(&acct_id).is_none());

        // 4) Stale UpdateAccountCompleted (both Ok and Err) ignored after form reset.
        let _ = state.update(Message::OpenEditAccount(acct_id.clone()));
        let old_edit_seq = state.sign_in_seq;
        let _ = state.update(Message::CancelSignIn);
        let _ = state.update(Message::OpenAddAccount);
        let active_add_seq = state.sign_in_seq;
        let count_before = state.snapshot.accounts.len();
        assert_eq!(
            state
                .update(Message::UpdateAccountCompleted(
                    old_edit_seq,
                    Ok(dummy_account()),
                ))
                .units(),
            0
        );
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(state.sign_in_seq, active_add_seq);
        assert_eq!(state.snapshot.accounts.len(), count_before);
        let _ = state.update(Message::CancelSignIn);
        assert_eq!(
            state
                .update(Message::UpdateAccountCompleted(
                    old_edit_seq,
                    Err(String::from("stale-edit-err")),
                ))
                .units(),
            0
        );
        assert!(state.error_banner.is_none());

        // 5) AccountPreferenceUpdated(Err) for a deleted/absent account must NOT recreate identity_drafts entry.
        let ghost_id = AccountId::new_v7();
        assert_eq!(
            state
                .update(Message::AccountPreferenceUpdated(
                    ghost_id.clone(),
                    false,
                    Err(String::from("Account not found")),
                ))
                .units(),
            0
        );
        assert!(!state.identity_drafts.contains_key(&ghost_id));

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_mode_password_server_wiring_identity_error_recovery_and_snapshot_pruning() {
        let (root, _paths, creds, _imap, _smtp, core) =
            boot_controllable_test_core("edit-prune", Ok(()), Ok(())).await;
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        // Seed two accounts: iCloud (distinct imap_username) and Fastmail.
        let _ = state.update(Message::EmailChanged(String::from("alice@icloud.com")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("old-icloud-pass")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Personal")));
        let _ = state.update(Message::FromEmailChanged(String::from("hello@m41domain.example")));
        let _ = state.update(Message::ImapUsernameChanged(String::from("alice-imap")));
        let t1 = state.update(Message::ConnectSubmitted);
        let m1 = match drive_single_task(t1).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let r1 = state.update(m1);
        let s1 = match drive_single_task(r1).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(s1);
        let acct1_id = state.snapshot.accounts[0].account_id.clone();

        let _ = state.update(Message::OpenPreferences);
        let _ = state.update(Message::OpenAddAccount);
        let _ = state.update(Message::SelectPreset(ProviderKind::Fastmail));
        let _ = state.update(Message::EmailChanged(String::from("work@fastmail.fm")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("fast-pass")));
        let _ = state.update(Message::DisplayNameChanged(String::from("Work")));
        let _ = state.update(Message::FromEmailChanged(String::from("work@fastmail.fm")));
        let t2 = state.update(Message::ConnectSubmitted);
        let m2 = match drive_single_task(t2).await {
            Action::Output(msg) => msg,
            other => panic!("expected AddAccountCompleted, got {other:?}"),
        };
        let r2 = state.update(m2);
        let s2 = match drive_single_task(r2).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(s2);
        let acct2_id = state.snapshot.accounts[1].account_id.clone();

        // 1) Edit mode: EmailChanged preserves custom imap_username; invalid port rejected keeping fields;
        //    provider/server edits + PasswordChanged persist to snapshot and update keyring.
        let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
        let _ = state.update(Message::EmailChanged(String::from("alice2@icloud.com")));
        assert_eq!(state.sign_in.imap_username, "alice-imap");
        assert_eq!(state.sign_in.smtp_username, "alice2@icloud.com");

        let _ = state.update(Message::ImapPortChanged(String::from("0")));
        assert_eq!(state.update(Message::ConnectSubmitted).units(), 0);
        assert_eq!(state.error_banner.as_deref(), Some("Invalid IMAP port"));
        assert_eq!(state.sign_in.smtp_username, "alice2@icloud.com");

        let _ = state.update(Message::SelectPreset(ProviderKind::Custom));
        let _ = state.update(Message::DisplayNameChanged(String::from("SelfHost")));
        let _ = state.update(Message::ImapHostChanged(String::from("imap.selfhost.example")));
        let _ = state.update(Message::ImapPortChanged(String::from("1993")));
        let _ = state.update(Message::ImapTlsModeSelected(TlsMode::RequiredStartTls));
        let _ = state.update(Message::SmtpHostChanged(String::from("smtp.selfhost.example")));
        let _ = state.update(Message::SmtpPortChanged(String::from("2465")));
        let _ = state.update(Message::SmtpTlsModeSelected(TlsMode::ImplicitTls));
        let _ = state.update(Message::SmtpUsernameChanged(String::from("smtp-selfhost")));
        let _ = state.update(Message::PasswordChanged(SecretString::new("replaced-secret-pw")));

        let save_task = state.update(Message::ConnectSubmitted);
        let save_msg = match drive_single_task(save_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let reload_save = state.update(save_msg);
        let snap_save = match drive_single_task(reload_save).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap_save);

        let edited = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct1_id)
            .expect("edited acct1");
        assert_eq!(edited.display_name, "SelfHost");
        assert_eq!(edited.provider_kind, ProviderKind::Custom);
        assert_eq!(edited.imap_host, "imap.selfhost.example");
        assert_eq!(edited.imap_port, 1993);
        assert_eq!(edited.imap_tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(edited.imap_username, "alice-imap");
        assert_eq!(edited.smtp_host, "smtp.selfhost.example");
        assert_eq!(edited.smtp_port, 2465);
        assert_eq!(edited.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(edited.smtp_username, "smtp-selfhost");
        let sole_ident = edited.sender_identities[0].identity_id.clone();
        assert_eq!(
            creds
                .get(&acct1_id, CredentialSlot::ImapPass)
                .expect("imap updated")
                .expose_secret(),
            "replaced-secret-pw"
        );
        assert_eq!(
            creds
                .get(&acct1_id, CredentialSlot::SmtpPass)
                .expect("smtp updated")
                .expose_secret(),
            "replaced-secret-pw"
        );

        // 1b) Non-iCloud Edit prefill (Fastmail) preserves provider/server fields and mirrors
        //     EmailChanged into both imap_username and smtp_username when usernames start equal.
        let _ = state.update(Message::OpenEditAccount(acct2_id.clone()));
        assert_eq!(state.sign_in.provider, ProviderKind::Fastmail);
        assert_eq!(state.sign_in.imap_host, "imap.fastmail.com");
        assert_eq!(state.sign_in.imap_port, "993");
        assert_eq!(state.sign_in.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(state.sign_in.smtp_host, "smtp.fastmail.com");
        assert_eq!(state.sign_in.smtp_port, "465");
        assert_eq!(state.sign_in.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(state.sign_in.imap_username, "work@fastmail.fm");
        assert_eq!(state.sign_in.smtp_username, "work@fastmail.fm");
        let _ = state.update(Message::EmailChanged(String::from("work2@fastmail.fm")));
        assert_eq!(state.sign_in.imap_username, "work2@fastmail.fm");
        assert_eq!(state.sign_in.smtp_username, "work2@fastmail.fm");
        let save_fast_task = state.update(Message::ConnectSubmitted);
        let save_fast_msg = match drive_single_task(save_fast_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected UpdateAccountCompleted, got {other:?}"),
        };
        let reload_fast = state.update(save_fast_msg);
        let snap_fast = match drive_single_task(reload_fast).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded, got {other:?}"),
        };
        let _ = state.update(snap_fast);
        let fast_edited = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct2_id)
            .expect("edited acct2");
        assert_eq!(fast_edited.provider_kind, ProviderKind::Fastmail);
        assert_eq!(fast_edited.imap_host, "imap.fastmail.com");
        assert_eq!(fast_edited.imap_port, 993);
        assert_eq!(fast_edited.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(fast_edited.smtp_host, "smtp.fastmail.com");
        assert_eq!(fast_edited.smtp_port, 465);
        assert_eq!(fast_edited.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(fast_edited.imap_username, "work2@fastmail.fm");
        assert_eq!(fast_edited.smtp_username, "work2@fastmail.fm");

        // 2) draft.busy dedupe and AccountPreferenceUpdated(_, _, Err(_)) recovery.
        let _ = state.update(Message::ToggleIdentities(acct1_id.clone()));
        let _ = state.update(Message::IdentityDraftNameChanged(
            acct1_id.clone(),
            String::from("Sales"),
        ));
        let _ = state.update(Message::IdentityDraftEmailChanged(
            acct1_id.clone(),
            String::from("sales@m41domain.example"),
        ));
        let bad_del_task =
            state.update(Message::DeleteIdentity(acct1_id.clone(), sole_ident.clone()));
        assert!(state.identity_drafts.get(&acct1_id).expect("draft").busy);

        // While draft.busy is true, duplicate mutations and input edits are ignored.
        assert_eq!(
            state
                .update(Message::AddIdentitySubmitted(acct1_id.clone()))
                .units(),
            0
        );
        assert_eq!(
            state
                .update(Message::SetDefaultIdentity(
                    acct1_id.clone(),
                    sole_ident.clone(),
                ))
                .units(),
            0
        );
        assert_eq!(
            state
                .update(Message::DeleteIdentity(acct1_id.clone(), sole_ident))
                .units(),
            0
        );
        let _ = state.update(Message::IdentityDraftNameChanged(
            acct1_id.clone(),
            String::from("IgnoredWhileBusy"),
        ));
        assert_eq!(
            state.identity_drafts.get(&acct1_id).expect("draft").display_name,
            "Sales"
        );

        let bad_del_msg = match drive_single_task(bad_del_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected AccountPreferenceUpdated, got {other:?}"),
        };
        let _ = state.update(bad_del_msg);
        let recovered_draft = state.identity_drafts.get(&acct1_id).expect("draft");
        assert!(!recovered_draft.busy);
        assert_eq!(
            recovered_draft.error.as_deref(),
            Some("Cannot delete sole sender identity")
        );
        assert_eq!(recovered_draft.display_name, "Sales");
        assert_eq!(recovered_draft.email_address, "sales@m41domain.example");

        // 3) Synthetic SnapshotLoaded(Ok) removing acct1 while editing acct1 -> editing_missing
        //    resets SignInForm, clears banner, returns to Preferences, and prunes all per-account maps.
        let _ = state.update(Message::TestAccountConnection(acct1_id.clone()));
        state
            .account_statuses
            .insert(acct1_id.clone(), AccountRowStatus::Connected);
        state
            .account_statuses
            .insert(acct2_id.clone(), AccountRowStatus::Connected);
        let _ = state.update(Message::ToggleIdentities(acct2_id.clone()));
        let _ = state.update(Message::OpenEditAccount(acct1_id.clone()));
        state.error_banner = Some(String::from("Old edit error"));

        let acct2_summary = state
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == acct2_id)
            .expect("acct2")
            .clone();
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: Some(acct2_id.clone()),
                    updated_at_ms: 100,
                },
                accounts: vec![acct2_summary],
            }),
        ));
        assert_eq!(state.surface, ActiveSurface::Preferences);
        assert_eq!(
            state.sign_in.mode,
            SignInMode::Add {
                return_to_preferences: false
            }
        );
        assert!(state.sign_in.display_name.is_empty());
        assert!(state.error_banner.is_none());
        assert!(!state.testing_accounts.contains_key(&acct1_id));
        assert!(!state.test_seq.contains_key(&acct1_id));
        assert!(!state.account_statuses.contains_key(&acct1_id));
        assert!(!state.expanded_identities.contains(&acct1_id));
        assert!(!state.identity_drafts.contains_key(&acct1_id));
        assert!(state.account_statuses.contains_key(&acct2_id));
        assert!(state.expanded_identities.contains(&acct2_id));

        // 4) Synthetic SnapshotLoaded(Ok) removing the last remaining account resets SignInForm,
        //    clears banner, switches to SignIn, and empties all per-account maps.
        let _ = state.update(Message::TestAccountConnection(acct2_id.clone()));
        let _ = state.update(Message::IdentityDraftNameChanged(
            acct2_id.clone(),
            String::from("Keep"),
        ));
        let _ = state.update(Message::OpenEditAccount(acct2_id.clone()));
        state.error_banner = Some(String::from("Edit error before wipe"));
        let _ = state.update(Message::SnapshotLoaded(
            state.snapshot_seq,
            Ok(AppSnapshot {
                settings: AppSettings {
                    global_notifications_enabled: true,
                    default_account_id: None,
                    updated_at_ms: 101,
                },
                accounts: Vec::new(),
            }),
        ));
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert_eq!(
            state.sign_in.mode,
            SignInMode::Add {
                return_to_preferences: false
            }
        );
        assert!(state.sign_in.display_name.is_empty());
        assert!(state.error_banner.is_none());
        assert!(state.testing_accounts.is_empty());
        assert!(state.test_seq.is_empty());
        assert!(state.account_statuses.is_empty());
        assert!(state.expanded_identities.is_empty());
        assert!(state.identity_drafts.is_empty());

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
