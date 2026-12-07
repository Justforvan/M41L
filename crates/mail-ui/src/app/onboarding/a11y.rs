//! Widget-contract accessibility model for Onboarding.
//!
//! Iced 0.14 exposes no native UIA/AccessKit tree, so roles, names, progress values, live text,
//! and focus targets are expressed here and asserted by tests. This is not a screen-reader claim.

#![allow(dead_code)]

use mail_core::domain::TlsMode;
use mail_core::presets::ALL_PROVIDERS;
use mail_core::service::SetupProtocol;

use super::copy;
use super::failure::SetupCause;
use super::session::{
    ConnectionPhase, OnboardingSession, ProtocolState, ProviderView, SessionMode, Step,
};

/// Progressbar and segment model for the current step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressModel {
    pub group_label: &'static str,
    pub min: u8,
    pub max: u8,
    pub now: u8,
    pub value_text: String,
    pub step_name: &'static str,
    pub segments: usize,
    pub filled: usize,
    pub focusable: bool,
}

/// Accessible names for onboarding's icon-only controls.
///
/// The view renders these names and the label-in-name test asserts the same model, so a
/// control cannot keep a passing test while shipping a different name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlNames {
    pub back: &'static str,
    pub provider_help: &'static str,
    pub back_to_providers: &'static str,
    pub advanced: &'static str,
    pub save_help: &'static str,
    pub close: &'static str,
}

pub fn control_names() -> ControlNames {
    ControlNames {
        back: copy::BACK,
        provider_help: copy::WHICH_PROVIDER,
        back_to_providers: copy::BACK_TO_PROVIDERS,
        advanced: copy::ADVANCED_TOGGLE_NAME,
        save_help: copy::SAVE_HELP,
        close: copy::CLOSE,
    }
}

impl OnboardingSession {
    /// Progress semantics: group `Setup progress`, min 1, max 5 or 4, one segment per step.
    pub fn progress(&self) -> ProgressModel {
        let now = self.step_index();
        let max = self.total();
        ProgressModel {
            group_label: copy::GROUP_LABEL,
            min: 1,
            max,
            now,
            value_text: format!("Step {now} of {max}, {}", self.step_name()),
            step_name: self.step_name(),
            segments: max as usize,
            filled: now as usize,
            focusable: false,
        }
    }

    /// Visible heading for the current step; the Custom sub-state renames Provider to Server.
    pub fn heading(&self) -> &'static str {
        match self.step {
            Step::Welcome => copy::WELCOME_HEADING,
            Step::Provider => match self.provider_view {
                ProviderView::Tiles => copy::PROVIDER_HEADING,
                ProviderView::CustomServers => copy::SERVER_HEADING,
            },
            Step::Email => copy::EMAIL_HEADING,
            Step::Connection => copy::CONNECTION_HEADING,
            Step::Done => copy::DONE_HEADING,
        }
    }

    /// Group name for one protocol status row.
    pub fn row_group_label(&self, protocol: SetupProtocol) -> String {
        let label = protocol_word(protocol);
        let state = row_state(protocol, self.imap, self.smtp);
        match state {
            ProtocolState::Checking => format!("{label} connection, checking"),
            ProtocolState::Verified => format!("{label} connection, verified"),
            ProtocolState::Failed(cause) => {
                format!("{label} connection, failed, {}", cause.word())
            }
        }
    }

    /// Accessible name for a row help trigger.
    pub fn row_help_name(&self, protocol: SetupProtocol) -> &'static str {
        match row_state(protocol, self.imap, self.smtp) {
            ProtocolState::Failed(SetupCause::Password) => copy::WHICH_PASSWORD,
            _ => copy::CONNECTION_HELP,
        }
    }

    /// Returns `true` when the modal can be opened from that row.
    pub fn row_help_available(&self, protocol: SetupProtocol) -> bool {
        matches!(
            row_state(protocol, self.imap, self.smtp),
            ProtocolState::Failed(_)
        )
    }

    /// The one polite live message for the current state change.
    pub fn live_message(&self) -> Option<String> {
        if let Some(announcement) = self.announcement.as_ref() {
            return Some(announcement.clone());
        }
        if self.step == Step::Connection {
            return Some(self.connection_live_message());
        }
        None
    }

    fn connection_live_message(&self) -> String {
        match self.phase {
            ConnectionPhase::Testing => format!(
                "{}; {}",
                self.row_group_label(SetupProtocol::Imap),
                self.row_group_label(SetupProtocol::Smtp)
            ),
            ConnectionPhase::Ready | ConnectionPhase::Saving => {
                format!(
                    "{}; {}",
                    self.row_group_label(SetupProtocol::Imap),
                    self.row_group_label(SetupProtocol::Smtp)
                )
            }
            ConnectionPhase::Failed => self
                .failures
                .first()
                .map(|failure| copy::failure_sentence(&failure.message))
                .unwrap_or_else(|| copy::RETRY.to_owned()),
            ConnectionPhase::SaveFailed => self
                .save_failure
                .as_ref()
                .map(|save| {
                    format!(
                        "{} {}",
                        copy::save_layer_sentence(save.layer),
                        copy::SAVE_NOT_SAVED
                    )
                })
                .unwrap_or_else(|| copy::RETRY.to_owned()),
        }
    }

    /// Description carried by the primary pill.
    pub fn primary_description(&self) -> Option<&'static str> {
        (self.step == Step::Connection && self.phase == ConnectionPhase::Ready)
            .then_some(copy::SAVE_DESCRIPTION)
    }

    /// Accessible description for the Email field's example; never a visible placeholder.
    pub fn email_example(&self) -> &'static str {
        copy::email_example(self.provider)
    }

    /// Visible Custom host placeholders. The view and the copy budget share this source.
    pub fn imap_host_placeholder(&self) -> &'static str {
        copy::IMAP
    }

    /// Visible Custom host placeholders. The view and the copy budget share this source.
    pub fn smtp_host_placeholder(&self) -> &'static str {
        copy::SMTP
    }

    /// Step-3 password eye name for its current visibility.
    pub fn primary_eye_name(&self) -> &'static str {
        if self.password_visible {
            copy::HIDE_PASSWORD
        } else {
            copy::SHOW_PASSWORD
        }
    }

    /// Advanced protocol eye name for its current visibility.
    pub fn protocol_eye_name(&self, protocol: SetupProtocol) -> &'static str {
        match protocol {
            SetupProtocol::Imap => {
                if self.custom.imap_password_visible {
                    copy::HIDE_IMAP_PASSWORD
                } else {
                    copy::SHOW_IMAP_PASSWORD
                }
            }
            SetupProtocol::Smtp => {
                if self.custom.smtp_password_visible {
                    copy::HIDE_SMTP_PASSWORD
                } else {
                    copy::SHOW_SMTP_PASSWORD
                }
            }
        }
    }

    /// Description for the step-3 password field.
    pub fn password_description(&self) -> Option<String> {
        if self.provider != mail_core::domain::ProviderKind::Custom {
            return None;
        }
        if self.primary_required() {
            Some(format!(
                "{} {}",
                copy::PRIMARY_FALLBACK_DESCRIPTION,
                copy::PRIMARY_OPTIONAL_DESCRIPTION
            ))
        } else {
            Some(copy::PRIMARY_FALLBACK_DESCRIPTION.to_owned())
        }
    }

    /// Returns `true` when the current mode shows a Welcome step.
    pub fn welcome_present(&self) -> bool {
        self.mode == SessionMode::FirstRun
    }

    /// Every visible string the current step and state paint, user data and numerals included.
    ///
    /// Production copy constants feed this list, so the copy-budget test checks what the views
    /// actually render rather than comparing the allowlist with itself.
    pub fn visible_strings(&self) -> Vec<String> {
        let mut strings = vec![format!("{}/{}", self.step_index(), self.total())];
        match self.step {
            Step::Welcome => strings.push(copy::WELCOME_HEADING.to_owned()),
            Step::Provider => {
                strings.push(self.heading().to_owned());
                match self.provider_view {
                    ProviderView::Tiles => {
                        for kind in ALL_PROVIDERS {
                            strings.push(copy::provider_label(kind).to_owned());
                        }
                    }
                    ProviderView::CustomServers => {
                        strings.push(copy::IMAP.to_owned());
                        strings.push(copy::SMTP.to_owned());
                        strings.push(self.imap_host_placeholder().to_owned());
                        strings.push(self.smtp_host_placeholder().to_owned());
                        strings.push(self.custom.imap_port.clone());
                        strings.push(self.custom.smtp_port.clone());
                        if self.custom.advanced_open {
                            strings.push(copy::USERNAME.to_owned());
                            strings.push(copy::PASSWORD.to_owned());
                            for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                                strings.push(copy::tls_label(mode).to_owned());
                            }
                        }
                    }
                }
            }
            Step::Email => {
                strings.push(copy::provider_label(self.provider).to_owned());
                strings.push(copy::EMAIL_HEADING.to_owned());
                strings.push(copy::password_name(self.provider).to_owned());
                if let Some(hint) = self.mismatch_hint() {
                    strings.push(copy::provider_label(hint).to_owned());
                }
            }
            Step::Connection => {
                strings.push(copy::CONNECTION_HEADING.to_owned());
                strings.push(copy::IMAP.to_owned());
                strings.push(copy::SMTP.to_owned());
                for state in [self.imap, self.smtp] {
                    strings.push(row_state_word(state).to_owned());
                    if let ProtocolState::Failed(cause) = state {
                        strings.push(cause.word().to_owned());
                    }
                }
                if self.save_failure.is_some() {
                    strings.push(SetupCause::Save.word().to_owned());
                }
                if self.phase == ConnectionPhase::Failed
                    && self
                        .failures
                        .first()
                        .is_some_and(|failure| failure.action.edit.is_some())
                {
                    strings.push(copy::EDIT_DETAILS.to_owned());
                }
            }
            Step::Done => {
                strings.push(copy::DONE_HEADING.to_owned());
                strings.push(self.email.trim().to_owned());
            }
        }
        strings.push(self.primary_label().to_owned());
        strings
    }

    /// Back is available on every step except Welcome, Done, and Saving.
    pub fn back_available(&self) -> bool {
        !matches!(self.step, Step::Welcome | Step::Done) && !self.is_saving()
    }
}

fn row_state_word(state: ProtocolState) -> &'static str {
    match state {
        ProtocolState::Checking => copy::CHECKING,
        ProtocolState::Verified => copy::VERIFIED,
        ProtocolState::Failed(_) => copy::FAILED,
    }
}

fn protocol_word(protocol: SetupProtocol) -> &'static str {
    match protocol {
        SetupProtocol::Imap => copy::IMAP,
        SetupProtocol::Smtp => copy::SMTP,
    }
}

fn row_state(protocol: SetupProtocol, imap: ProtocolState, smtp: ProtocolState) -> ProtocolState {
    match protocol {
        SetupProtocol::Imap => imap,
        SetupProtocol::Smtp => smtp,
    }
}
