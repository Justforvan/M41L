//! Sign In and Edit Account form state, request builders, and update handlers.

mod view;

use std::sync::Arc;

use iced::Task;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountSummary, AddAccountRequest, ProviderKind, TlsMode,
    UpdateAccountConnectionRequest,
};
use mail_core::presets::preset_for;

use super::{ActiveSurface, AppState, Message, format_user_error};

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

    /// Retained v1 add form used by regression tests; the user-facing add flow is Onboarding.
    #[cfg(test)]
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

    /// Returns the provider-specific `Email` placeholder for the active preset.
    pub fn email_placeholder(&self) -> &'static str {
        preset_for(self.provider).email_placeholder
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
        self.onboarding = None;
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
                self.onboarding = None;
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
}
