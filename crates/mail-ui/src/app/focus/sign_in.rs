//! Sign In / Edit Account stop builder.
//!
//! Stops are rebuilt from current state on every key event so a stale list can never strand
//! focus. Text stops carry a widget `Id` and are focused with `operation::focus`; they are
//! skipped by Enter/Space so Iced keeps inserting text while an IME composition is active.

use mail_core::domain::TlsMode;
use mail_core::presets::ALL_PROVIDERS;

use super::{
    FocusStop, SIGN_IN_EMAIL_ID, SIGN_IN_FROM_ID, SIGN_IN_IMAP_HOST_ID, SIGN_IN_IMAP_PORT_ID,
    SIGN_IN_IMAP_USER_ID, SIGN_IN_NAME_ID, SIGN_IN_PASSWORD_ID, SIGN_IN_SMTP_HOST_ID,
    SIGN_IN_SMTP_PORT_ID, SIGN_IN_SMTP_USER_ID, SignInFocus, SurfaceFocus, stop, text,
};
use crate::app::{AppState, Message};

impl AppState {
    pub(super) fn sign_in_focus_stops(&self) -> Vec<FocusStop> {
        if self.sign_in.connecting {
            return Vec::new();
        }
        let has_accounts = !self.snapshot.accounts.is_empty();
        let mut stops = Vec::new();
        if has_accounts {
            stops.push(stop(
                SurfaceFocus::SignIn(SignInFocus::Back),
                Message::CancelSignIn,
            ));
        }
        for kind in ALL_PROVIDERS {
            stops.push(stop(
                SurfaceFocus::SignIn(SignInFocus::Preset(kind)),
                Message::SelectPreset(kind),
            ));
        }
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::Email),
            SIGN_IN_EMAIL_ID,
        ));
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::Password),
            SIGN_IN_PASSWORD_ID,
        ));
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::DisplayName),
            SIGN_IN_NAME_ID,
        ));
        if !self.sign_in.is_edit() {
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::FromEmail),
                SIGN_IN_FROM_ID,
            ));
        }
        stops.push(stop(
            SurfaceFocus::SignIn(SignInFocus::ServersToggle),
            Message::ToggleServers,
        ));
        if self.sign_in.servers_expanded {
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapHost),
                SIGN_IN_IMAP_HOST_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapPort),
                SIGN_IN_IMAP_PORT_ID,
            ));
            for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                stops.push(stop(
                    SurfaceFocus::SignIn(SignInFocus::ImapTls(mode)),
                    Message::ImapTlsModeSelected(mode),
                ));
            }
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapUsername),
                SIGN_IN_IMAP_USER_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpHost),
                SIGN_IN_SMTP_HOST_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpPort),
                SIGN_IN_SMTP_PORT_ID,
            ));
            for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                stops.push(stop(
                    SurfaceFocus::SignIn(SignInFocus::SmtpTls(mode)),
                    Message::SmtpTlsModeSelected(mode),
                ));
            }
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpUsername),
                SIGN_IN_SMTP_USER_ID,
            ));
        }
        if has_accounts {
            stops.push(stop(
                SurfaceFocus::SignIn(SignInFocus::Cancel),
                Message::CancelSignIn,
            ));
        }
        stops.push(stop(
            SurfaceFocus::SignIn(SignInFocus::Connect),
            Message::ConnectSubmitted,
        ));
        stops
    }
}
