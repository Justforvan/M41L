//! Onboarding stop builder: step order, Custom Advanced fields, and the help-modal trap.

use mail_core::domain::TlsMode;
use mail_core::presets::ALL_PROVIDERS;
use mail_core::service::SetupProtocol;

use super::{
    FocusStop, ONBOARDING_EMAIL_ID, ONBOARDING_IMAP_HOST_ID, ONBOARDING_IMAP_PASSWORD_ID,
    ONBOARDING_IMAP_PORT_ID, ONBOARDING_IMAP_USER_ID, ONBOARDING_PASSWORD_ID,
    ONBOARDING_SMTP_HOST_ID, ONBOARDING_SMTP_PASSWORD_ID, ONBOARDING_SMTP_PORT_ID,
    ONBOARDING_SMTP_USER_ID, OnboardingFocus, SurfaceFocus, stop, text,
};
use crate::app::onboarding::{
    ConnectionPhase, HelpLink, HelpMode, OnboardingSession, ProviderView, Step,
};
use crate::app::{AppState, Message};

fn onboarding(target: OnboardingFocus) -> SurfaceFocus {
    SurfaceFocus::Onboarding(target)
}

/// The only external link a password modal can open.
pub(super) fn help_link(mode: &HelpMode) -> Option<HelpLink> {
    match mode {
        HelpMode::Password(mail_core::domain::ProviderKind::ICloud) => Some(HelpLink::AppleId),
        HelpMode::Password(mail_core::domain::ProviderKind::Gmail) => {
            Some(HelpLink::GoogleAppPasswords)
        }
        _ => None,
    }
}

impl AppState {
    pub(crate) fn onboarding_focus_stops(&self) -> Vec<FocusStop> {
        let Some(session) = self.onboarding.as_ref() else {
            return Vec::new();
        };
        if let Some(help) = &session.help {
            let mut stops = vec![stop(
                onboarding(OnboardingFocus::HelpClose),
                Message::OnboardingCloseHelp,
            )];
            if matches!(help.mode, HelpMode::Password(_)) {
                stops.push(stop(
                    onboarding(OnboardingFocus::HelpCopy),
                    Message::OnboardingCopyEmail,
                ));
            }
            if let Some(link) = help_link(&help.mode) {
                stops.push(stop(
                    onboarding(OnboardingFocus::HelpLink),
                    Message::OnboardingOpenExternalLink(link),
                ));
            }
            stops.push(stop(
                onboarding(OnboardingFocus::HelpDone),
                Message::OnboardingCloseHelp,
            ));
            return stops;
        }
        if session.is_saving() {
            return Vec::new();
        }
        match session.step {
            Step::Welcome => vec![self.onboarding_primary_stop()],
            Step::Provider => self.provider_stops(session),
            Step::Email => self.email_stops(session),
            Step::Connection => self.connection_stops(session),
            Step::Done => vec![self.onboarding_primary_stop()],
        }
    }

    fn onboarding_primary_stop(&self) -> FocusStop {
        stop(
            onboarding(OnboardingFocus::Primary),
            Message::OnboardingPrimaryPressed,
        )
    }

    fn provider_stops(&self, session: &OnboardingSession) -> Vec<FocusStop> {
        let mut stops = Vec::new();
        if session.back_available() {
            stops.push(stop(
                onboarding(OnboardingFocus::Back),
                Message::OnboardingBack,
            ));
        }
        stops.push(stop(
            onboarding(OnboardingFocus::ProviderHelp),
            Message::OnboardingOpenHelp(crate::app::onboarding::HelpTrigger::ProviderHelp),
        ));
        match session.provider_view {
            ProviderView::Tiles => {
                for kind in ALL_PROVIDERS {
                    stops.push(stop(
                        onboarding(OnboardingFocus::ProviderTile(kind)),
                        Message::OnboardingProviderSelected(kind),
                    ));
                }
            }
            ProviderView::CustomServers => {
                stops.push(stop(
                    onboarding(OnboardingFocus::ShowTiles),
                    Message::OnboardingShowProviderTiles,
                ));
                // The toggle is painted in the header row above the hosts.
                stops.push(stop(
                    onboarding(OnboardingFocus::AdvancedToggle),
                    Message::OnboardingToggleAdvanced,
                ));
                stops.push(text(
                    onboarding(OnboardingFocus::ImapHost),
                    ONBOARDING_IMAP_HOST_ID,
                ));
                stops.push(text(
                    onboarding(OnboardingFocus::SmtpHost),
                    ONBOARDING_SMTP_HOST_ID,
                ));
                if session.custom.advanced_open {
                    stops.push(text(
                        onboarding(OnboardingFocus::ImapPort),
                        ONBOARDING_IMAP_PORT_ID,
                    ));
                    stops.push(text(
                        onboarding(OnboardingFocus::SmtpPort),
                        ONBOARDING_SMTP_PORT_ID,
                    ));
                    for protocol in [SetupProtocol::Imap, SetupProtocol::Smtp] {
                        for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                            stops.push(stop(
                                onboarding(match protocol {
                                    SetupProtocol::Imap => OnboardingFocus::ImapTls(mode),
                                    SetupProtocol::Smtp => OnboardingFocus::SmtpTls(mode),
                                }),
                                Message::OnboardingCustomTlsSelected(protocol, mode),
                            ));
                        }
                    }
                    stops.push(text(
                        onboarding(OnboardingFocus::ImapUsername),
                        ONBOARDING_IMAP_USER_ID,
                    ));
                    stops.push(text(
                        onboarding(OnboardingFocus::SmtpUsername),
                        ONBOARDING_SMTP_USER_ID,
                    ));
                    stops.push(text(
                        onboarding(OnboardingFocus::ImapPassword),
                        ONBOARDING_IMAP_PASSWORD_ID,
                    ));
                    stops.push(stop(
                        onboarding(OnboardingFocus::ImapEye),
                        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Imap),
                    ));
                    stops.push(text(
                        onboarding(OnboardingFocus::SmtpPassword),
                        ONBOARDING_SMTP_PASSWORD_ID,
                    ));
                    stops.push(stop(
                        onboarding(OnboardingFocus::SmtpEye),
                        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Smtp),
                    ));
                }
            }
        }
        stops.push(self.onboarding_primary_stop());
        stops
    }

    fn email_stops(&self, session: &OnboardingSession) -> Vec<FocusStop> {
        let mut stops = Vec::new();
        if session.back_available() {
            stops.push(stop(
                onboarding(OnboardingFocus::Back),
                Message::OnboardingBack,
            ));
        }
        stops.push(text(
            onboarding(OnboardingFocus::Email),
            ONBOARDING_EMAIL_ID,
        ));
        if let Some(hint) = session.mismatch_hint() {
            stops.push(stop(
                onboarding(OnboardingFocus::MismatchChip(hint)),
                Message::OnboardingMismatchChipPressed,
            ));
        }
        stops.push(text(
            onboarding(OnboardingFocus::Password),
            ONBOARDING_PASSWORD_ID,
        ));
        stops.push(stop(
            onboarding(OnboardingFocus::PasswordHelp),
            Message::OnboardingOpenHelp(crate::app::onboarding::HelpTrigger::PasswordHelp),
        ));
        stops.push(stop(
            onboarding(OnboardingFocus::PasswordEye),
            Message::OnboardingTogglePasswordVisibility,
        ));
        stops.push(self.onboarding_primary_stop());
        stops
    }

    fn connection_stops(&self, session: &OnboardingSession) -> Vec<FocusStop> {
        let mut stops = Vec::new();
        if session.back_available() {
            stops.push(stop(
                onboarding(OnboardingFocus::Back),
                Message::OnboardingBack,
            ));
        }
        stops.push(FocusStop {
            target: onboarding(OnboardingFocus::StatusRegion),
            activate: None,
            text_id: None,
        });
        for protocol in [SetupProtocol::Imap, SetupProtocol::Smtp] {
            if session.row_help_available(protocol) {
                stops.push(stop(
                    onboarding(OnboardingFocus::RowHelp(protocol)),
                    Message::OnboardingOpenHelp(crate::app::onboarding::HelpTrigger::RowHelp(
                        protocol,
                    )),
                ));
            }
        }
        if session.phase == ConnectionPhase::Failed
            && session
                .failures
                .first()
                .is_some_and(|failure| failure.action.edit.is_some())
        {
            stops.push(stop(
                onboarding(OnboardingFocus::EditDetails),
                Message::OnboardingEditDetails,
            ));
        }
        if session.save_failure.is_some() {
            stops.push(stop(
                onboarding(OnboardingFocus::SaveHelp),
                Message::OnboardingOpenHelp(crate::app::onboarding::HelpTrigger::SaveHelp),
            ));
        }
        if session.primary_enabled() {
            stops.push(self.onboarding_primary_stop());
        }
        stops
    }
}
