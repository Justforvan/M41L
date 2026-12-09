//! Edit Account form state, request builder, and update handlers.

mod view;

use std::sync::Arc;

use iced::Task;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountSummary, ProviderKind, TlsMode, UpdateAccountConnectionRequest,
};
use mail_core::presets::preset_for;

use super::{ActiveSurface, AppState, Message, format_user_error};

/// Interactive state for the Edit Account form.
#[derive(Debug, Clone)]
pub struct SignInForm {
    pub account_id: Option<AccountId>,
    pub provider: ProviderKind,
    pub email: String,
    pub password: SecretString,
    pub display_name: String,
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
    /// Initializes an inactive form cleared to the local static `iCloud` preset defaults.
    pub fn new() -> Self {
        let preset = preset_for(ProviderKind::ICloud);
        Self {
            account_id: None,
            provider: preset.provider_kind,
            email: String::new(),
            password: SecretString::new(String::new()),
            display_name: String::new(),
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

    /// Initializes the edit form prefilled from an existing account with blank password.
    pub fn for_edit(account: &AccountSummary) -> Self {
        let email = account.smtp_username.clone();
        let imap_username_custom = account.imap_username != email;
        Self {
            account_id: Some(account.account_id.clone()),
            provider: account.provider_kind,
            email,
            password: SecretString::new(String::new()),
            display_name: account.display_name.clone(),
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

    #[cfg(test)]
    pub fn is_edit(&self) -> bool {
        self.account_id.is_some()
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

    /// Returns the provider hint for the active preset, when configured.
    pub fn active_hint(&self) -> Option<&'static str> {
        preset_for(self.provider).hint
    }

    /// Returns the provider-specific `Email` placeholder for the active preset.
    pub fn email_placeholder(&self) -> &'static str {
        preset_for(self.provider).email_placeholder
    }

    /// Builds an `UpdateAccountConnectionRequest` (blank password maps to `None`).
    pub fn build_update_request(&self) -> Result<UpdateAccountConnectionRequest, &'static str> {
        let Some(account_id) = &self.account_id else {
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

    pub(super) fn handle_cancel_sign_in(&mut self) -> Task<Message> {
        if self.sign_in.connecting || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.onboarding = None;
        self.reset_sign_in(SignInForm::new());
        self.error_banner = None;
        self.surface = ActiveSurface::Preferences;
        Task::none()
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
