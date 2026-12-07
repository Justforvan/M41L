//! Onboarding v2: five-step first run and four-step add-account session handlers.
//!
//! The session is in memory only. Nothing is written before the `Continue` that enters `Saving`.

mod a11y;
pub(crate) mod copy;
mod failure;
mod session;
mod view;

#[allow(unused_imports)]
pub(crate) use self::a11y::{ControlNames, control_names};
pub(crate) use self::copy::HelpLink;
#[allow(unused_imports)]
pub(crate) use self::failure::{
    FailureMessage, FailurePrimary, ModalKind, PasswordSource, SaveFailure, SaveFailureView,
    SaveLayer, SetupCause, SetupFailureView, SetupField, SetupStage, classify_save_failure,
    classify_test_failure, classify_validation_error,
};
#[allow(unused_imports)]
pub(crate) use self::session::{
    ConnectionFailures, ConnectionPhase, CopyState, CustomDraft, EntrySurface, FieldErrors, Gate,
    HelpMode, HelpState, HelpTrigger, OnboardingSession, ProtocolState, ProviderView, SessionMode,
    Step,
};

use std::sync::Arc;

use iced::Task;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountSummary, AddAccountRequest, MailboxScope, ProviderKind, StandardFolder, TlsMode,
};
use mail_core::service::SetupProtocol;

use super::focus::{MailboxFocus, OnboardingFocus, SurfaceFocus, blur_surface_focus};
use super::{ActiveSurface, AppState, Message};

/// One primary-press result, applied after the session borrow ends.
enum PrimaryOutcome {
    None,
    Focus(OnboardingFocus),
    Launch {
        request: AddAccountRequest,
        attempt: u64,
        protocols: Vec<SetupProtocol>,
    },
    Save {
        request: AddAccountRequest,
        attempt: u64,
    },
    Land,
}

impl AppState {
    pub(super) fn start_first_run_onboarding(&mut self) -> Task<Message> {
        if self.surface == ActiveSurface::Onboarding && self.onboarding.is_some() {
            return Task::none();
        }
        self.begin_onboarding(SessionMode::FirstRun, EntrySurface::ColdLaunch);
        Task::none()
    }

    pub(super) fn start_add_account_onboarding(&mut self, entry: EntrySurface) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.begin_onboarding(SessionMode::AddAccount, entry);
        Task::none()
    }

    fn begin_onboarding(&mut self, mode: SessionMode, entry: EntrySurface) {
        let session = OnboardingSession::new(mode, entry);
        let focus = session.entry_focus();
        self.onboarding = Some(session);
        self.surface = ActiveSurface::Onboarding;
        self.surface_focus = Some(SurfaceFocus::Onboarding(focus));
        self.restored_focus = None;
        self.inspecting_removal = None;
        self.mailbox.floating_menu = None;
        self.error_banner = None;
    }

    pub(super) fn exit_onboarding_to_inbox(&mut self) -> Task<Message> {
        self.onboarding = None;
        self.surface_focus = None;
        self.surface = ActiveSurface::MailboxList;
        if self.mailbox.page_loaded {
            Task::none()
        } else {
            self.reload_mailbox_data_task()
        }
    }

    /// Returns `true` while Onboarding is in the non-cancellable `Saving` sub-state.
    pub(super) fn onboarding_saving(&self) -> bool {
        self.onboarding
            .as_ref()
            .is_some_and(|session| session.is_saving())
    }

    fn apply_onboarding_focus(&mut self, target: OnboardingFocus) -> Task<Message> {
        self.surface_focus = Some(SurfaceFocus::Onboarding(target));
        blur_surface_focus()
    }

    pub(super) fn handle_onboarding_provider_selected(
        &mut self,
        kind: ProviderKind,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.is_saving() {
            return Task::none();
        }
        session.provider = kind;
        session.provider_view = if kind == ProviderKind::Custom {
            ProviderView::CustomServers
        } else {
            ProviderView::Tiles
        };
        session.field_errors.clear();
        session.announcement = None;
        let focus = session.entry_focus();
        self.apply_onboarding_focus(focus)
    }

    pub(super) fn handle_onboarding_show_provider_tiles(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.is_saving() {
            return Task::none();
        }
        session.provider_view = ProviderView::Tiles;
        session.field_errors.clear_custom();
        let focus = session.entry_focus();
        self.apply_onboarding_focus(focus)
    }

    pub(super) fn handle_onboarding_custom_host_changed(
        &mut self,
        protocol: SetupProtocol,
        value: String,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_host = value;
                session.field_errors.imap_host = None;
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_host = value;
                session.field_errors.smtp_host = None;
            }
        }
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_custom_port_changed(
        &mut self,
        protocol: SetupProtocol,
        value: String,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_port = value;
                session.field_errors.imap_port = None;
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_port = value;
                session.field_errors.smtp_port = None;
            }
        }
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_custom_tls_selected(
        &mut self,
        protocol: SetupProtocol,
        mode: TlsMode,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_tls = mode;
                session.field_errors.imap_tls = None;
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_tls = mode;
                session.field_errors.smtp_tls = None;
            }
        }
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_custom_username_changed(
        &mut self,
        protocol: SetupProtocol,
        value: String,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_username_override = value;
                session.field_errors.imap_username = None;
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_username_override = value;
                session.field_errors.smtp_username = None;
            }
        }
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_custom_password_changed(
        &mut self,
        protocol: SetupProtocol,
        value: SecretString,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_password_override = value;
                session.field_errors.imap_password = None;
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_password_override = value;
                session.field_errors.smtp_password = None;
            }
        }
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_toggle_advanced(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        session.custom.advanced_open = !session.custom.advanced_open;
        Task::none()
    }

    pub(super) fn handle_onboarding_toggle_protocol_password_visibility(
        &mut self,
        protocol: SetupProtocol,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        let focus = match protocol {
            SetupProtocol::Imap => {
                session.custom.imap_password_visible = !session.custom.imap_password_visible;
                OnboardingFocus::ImapPassword
            }
            SetupProtocol::Smtp => {
                session.custom.smtp_password_visible = !session.custom.smtp_password_visible;
                OnboardingFocus::SmtpPassword
            }
        };
        session.email_touched = true;
        self.apply_onboarding_focus(focus)
    }

    pub(super) fn handle_onboarding_email_changed(&mut self, value: String) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        session.email = value;
        session.field_errors.email = None;
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_password_changed(
        &mut self,
        value: SecretString,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        session.password = value;
        session.field_errors.password = None;
        session.email_touched = true;
        session.prepared_request = None;
        Task::none()
    }

    pub(super) fn handle_onboarding_toggle_password_visibility(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        session.password_visible = !session.password_visible;
        session.email_touched = true;
        self.apply_onboarding_focus(OnboardingFocus::Password)
    }

    pub(super) fn handle_onboarding_mismatch_chip_pressed(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        let Some(hint) = session.mismatch_hint() else {
            return Task::none();
        };
        session.provider = hint;
        session.provider_view = ProviderView::Tiles;
        session.field_errors.clear();
        Task::none()
    }

    pub(super) fn handle_onboarding_primary_pressed(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let outcome = self.primary_outcome();
        match outcome {
            PrimaryOutcome::None => Task::none(),
            PrimaryOutcome::Focus(target) => self.apply_onboarding_focus(target),
            PrimaryOutcome::Launch {
                request,
                attempt,
                protocols,
            } => {
                // Connection focus lands on the status region; retries keep it there.
                let focus = self
                    .onboarding
                    .as_ref()
                    .map(|session| session.entry_focus())
                    .unwrap_or(OnboardingFocus::StatusRegion);
                Task::batch([
                    self.apply_onboarding_focus(focus),
                    self.launch_setup_tests(request, attempt, &protocols),
                ])
            }
            PrimaryOutcome::Save { request, attempt } => {
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move { core.add_account(request).await },
                    move |result| Message::OnboardingSaveCompleted(attempt, result),
                )
            }
            PrimaryOutcome::Land => self.handle_onboarding_inbox_pressed(),
        }
    }

    fn primary_outcome(&mut self) -> PrimaryOutcome {
        let Some(session) = self.onboarding.as_mut() else {
            return PrimaryOutcome::None;
        };
        if !session.primary_enabled() {
            return PrimaryOutcome::None;
        }
        match session.step {
            Step::Welcome => {
                session.step = Step::Provider;
                session.announcement = Some(session.progress().value_text);
                PrimaryOutcome::Focus(session.entry_focus())
            }
            Step::Provider => match session.continue_from_provider() {
                Ok(()) => {
                    session.announcement = Some(session.progress().value_text);
                    PrimaryOutcome::Focus(session.entry_focus())
                }
                Err(Gate::ProviderField(field)) => {
                    let message = copy::failure_sentence(&copy::failure_message_for_field(field));
                    session.announcement = Some(message);
                    PrimaryOutcome::Focus(session::focus_for_custom_field(field))
                }
                Err(Gate::Field(_)) => PrimaryOutcome::None,
            },
            Step::Email => {
                session.email_touched = true;
                let accounts = self.snapshot.accounts.clone();
                match session.continue_from_email(&accounts) {
                    Ok(request) => {
                        session.connection_attempt_id =
                            session.connection_attempt_id.wrapping_add(1);
                        let attempt = session.connection_attempt_id;
                        session.imap = ProtocolState::Checking;
                        session.smtp = ProtocolState::Checking;
                        session.phase = ConnectionPhase::Testing;
                        session.failures.clear();
                        session.save_failure = None;
                        session.step = Step::Connection;
                        session.announcement = Some(session.progress().value_text);
                        PrimaryOutcome::Launch {
                            request,
                            attempt,
                            protocols: vec![SetupProtocol::Imap, SetupProtocol::Smtp],
                        }
                    }
                    Err(Gate::Field(field)) => {
                        let message =
                            copy::failure_sentence(&copy::failure_message_for_field(field));
                        session.announcement = Some(message);
                        PrimaryOutcome::Focus(session::focus_for_custom_field(field))
                    }
                    Err(Gate::ProviderField(field)) => {
                        session.step = Step::Provider;
                        session.provider_view = ProviderView::CustomServers;
                        session.custom.advanced_open = true;
                        let message =
                            copy::failure_sentence(&copy::failure_message_for_field(field));
                        session.announcement = Some(message);
                        PrimaryOutcome::Focus(session::focus_for_custom_field(field))
                    }
                }
            }
            Step::Connection => match session.phase {
                ConnectionPhase::Ready => {
                    let (Some(request), true) = (
                        session.prepared_request.clone(),
                        session.imap == ProtocolState::Verified
                            && session.smtp == ProtocolState::Verified,
                    ) else {
                        return PrimaryOutcome::None;
                    };
                    session.save_attempt_id = session.save_attempt_id.wrapping_add(1);
                    let attempt = session.save_attempt_id;
                    session.phase = ConnectionPhase::Saving;
                    session.announcement = Some(copy::SAVING.to_owned());
                    PrimaryOutcome::Save { request, attempt }
                }
                ConnectionPhase::Failed => {
                    let request = session.prepared_request.clone();
                    let failed = session.failed_protocols();
                    let Some(request) = request.filter(|_| !failed.is_empty()) else {
                        return PrimaryOutcome::None;
                    };
                    session.connection_attempt_id = session.connection_attempt_id.wrapping_add(1);
                    let attempt = session.connection_attempt_id;
                    session.failures.clear();
                    for protocol in &failed {
                        match protocol {
                            SetupProtocol::Imap => session.imap = ProtocolState::Checking,
                            SetupProtocol::Smtp => session.smtp = ProtocolState::Checking,
                        }
                    }
                    session.phase = ConnectionPhase::Testing;
                    session.announcement = Some(copy::TESTING.to_owned());
                    PrimaryOutcome::Launch {
                        request,
                        attempt,
                        protocols: failed,
                    }
                }
                ConnectionPhase::SaveFailed => {
                    let Some(request) = session.prepared_request.clone() else {
                        return PrimaryOutcome::None;
                    };
                    session.save_attempt_id = session.save_attempt_id.wrapping_add(1);
                    let attempt = session.save_attempt_id;
                    session.phase = ConnectionPhase::Saving;
                    session.save_failure = None;
                    session.announcement = Some(copy::SAVING.to_owned());
                    PrimaryOutcome::Save { request, attempt }
                }
                ConnectionPhase::Testing | ConnectionPhase::Saving => PrimaryOutcome::None,
            },
            Step::Done => PrimaryOutcome::Land,
        }
    }

    fn launch_setup_tests(
        &self,
        request: AddAccountRequest,
        attempt: u64,
        protocols: &[SetupProtocol],
    ) -> Task<Message> {
        let tasks: Vec<Task<Message>> = protocols
            .iter()
            .map(|protocol| {
                let protocol = *protocol;
                let core = Arc::clone(&self.core);
                let request = request.clone();
                Task::perform(
                    async move { core.test_account_setup(&request, protocol).await },
                    move |result| Message::OnboardingProtocolTested(attempt, protocol, result),
                )
            })
            .collect();
        Task::batch(tasks)
    }

    pub(super) fn handle_onboarding_back(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.is_saving() {
            return Task::none();
        }
        match session.step {
            Step::Welcome | Step::Done => Task::none(),
            Step::Provider => match session.mode {
                SessionMode::FirstRun => {
                    session.step = Step::Welcome;
                    session.field_errors.clear_custom();
                    session.announcement = Some(session.progress().value_text);
                    let focus = session.entry_focus();
                    self.apply_onboarding_focus(focus)
                }
                SessionMode::AddAccount => self.exit_onboarding_to_inbox(),
            },
            Step::Email => {
                session.step = Step::Provider;
                session.field_errors.clear();
                session.announcement = Some(session.progress().value_text);
                let focus = session.entry_focus();
                self.apply_onboarding_focus(focus)
            }
            Step::Connection => {
                session.leave_connection();
                session.step = Step::Email;
                session.announcement = Some(session.progress().value_text);
                let focus = session.entry_focus();
                self.apply_onboarding_focus(focus)
            }
        }
    }

    pub(super) fn handle_onboarding_edit_details(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.is_saving() {
            return Task::none();
        }
        let Some(focus) = session.edit_details() else {
            return Task::none();
        };
        self.apply_onboarding_focus(focus)
    }

    pub(super) fn handle_onboarding_open_help(&mut self, trigger: HelpTrigger) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.is_saving() || session.help.is_some() {
            return Task::none();
        }
        let mode = match trigger {
            HelpTrigger::ProviderHelp => {
                if session.step != Step::Provider {
                    return Task::none();
                }
                HelpMode::Provider
            }
            HelpTrigger::PasswordHelp => {
                if session.step != Step::Email {
                    return Task::none();
                }
                session.email_touched = true;
                HelpMode::Password(session.provider)
            }
            HelpTrigger::RowHelp(protocol) => {
                if session.step != Step::Connection {
                    return Task::none();
                }
                let Some(view) = session.failures.for_protocol(protocol) else {
                    return Task::none();
                };
                match &view.modal {
                    ModalKind::Password(provider) => HelpMode::Password(*provider),
                    _ => HelpMode::Error(view.clone()),
                }
            }
            HelpTrigger::SaveHelp => {
                let Some(save) = session.save_failure.clone() else {
                    return Task::none();
                };
                HelpMode::Save(save.layer)
            }
        };
        session.help = Some(HelpState { mode, trigger });
        session.copy_state = CopyState::Idle;
        let focus = session.entry_focus();
        self.apply_onboarding_focus(focus)
    }

    pub(super) fn handle_onboarding_close_help(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        let Some(help) = session.help.take() else {
            return Task::none();
        };
        session.copy_state = CopyState::Idle;
        self.apply_onboarding_focus(help.trigger.focus_target())
    }

    pub(super) fn handle_onboarding_copy_email(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        let Some(HelpMode::Password(_)) = session.help.as_ref().map(|help| &help.mode) else {
            return Task::none();
        };
        let email = session.email.trim().to_owned();
        if email.is_empty() || session.copy_state == CopyState::Copied {
            return Task::none();
        }
        session.copy_state = CopyState::Copied;
        session.announcement = Some(copy::COPIED.to_owned());
        let copied = iced::clipboard::write(email);
        let reset = Task::perform(
            async {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            },
            |_| Message::OnboardingCopiedTimeout,
        );
        Task::batch([copied, reset])
    }

    pub(super) fn handle_onboarding_copied_timeout(&mut self) -> Task<Message> {
        if let Some(session) = self.onboarding.as_mut() {
            session.copy_state = CopyState::Idle;
            if session.announcement.as_deref() == Some(copy::COPIED) {
                session.announcement = None;
            }
        }
        Task::none()
    }

    pub(super) fn handle_onboarding_open_external_link(&mut self, link: HelpLink) -> Task<Message> {
        let Some(session) = self.onboarding.as_ref() else {
            return Task::none();
        };
        let allowed = matches!(
            (session.help.as_ref().map(|help| &help.mode), link),
            (
                Some(HelpMode::Password(ProviderKind::ICloud)),
                HelpLink::AppleId
            ) | (
                Some(HelpMode::Password(ProviderKind::Gmail)),
                HelpLink::GoogleAppPasswords
            )
        );
        if !allowed {
            return Task::none();
        }
        self.open_external_url(link.url());
        Task::none()
    }

    pub(super) fn handle_onboarding_protocol_tested(
        &mut self,
        attempt: u64,
        protocol: SetupProtocol,
        result: Result<(), mail_core::error::CoreError>,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.step != Step::Connection
            || session.phase != ConnectionPhase::Testing
            || attempt != session.connection_attempt_id
        {
            return Task::none();
        }
        let current = match protocol {
            SetupProtocol::Imap => session.imap,
            SetupProtocol::Smtp => session.smtp,
        };
        if current != ProtocolState::Checking {
            return Task::none();
        }
        let Some(request) = session.prepared_request.clone() else {
            return Task::none();
        };
        match result {
            Ok(()) => match protocol {
                SetupProtocol::Imap => {
                    session.imap = ProtocolState::Verified;
                    // An SMTP auth failure that settled first could not know IMAP would pass.
                    if let Some(failure) = session.failures.smtp.as_mut()
                        && failure.cause == SetupCause::Password
                        && matches!(
                            &failure.message,
                            FailureMessage::ICloudAuth
                                | FailureMessage::GmailAuth
                                | FailureMessage::FastmailAuth
                                | FailureMessage::CustomAuth
                        )
                    {
                        failure.message = FailureMessage::SmtpOnlyAuth;
                    }
                }
                SetupProtocol::Smtp => session.smtp = ProtocolState::Verified,
            },
            Err(error) => {
                let other_verified = match protocol {
                    SetupProtocol::Imap => session.smtp == ProtocolState::Verified,
                    SetupProtocol::Smtp => session.imap == ProtocolState::Verified,
                };
                let source = match protocol {
                    SetupProtocol::Imap => session.imap_password_source,
                    SetupProtocol::Smtp => session.smtp_password_source,
                };
                let view =
                    classify_test_failure(&error, protocol, &request, other_verified, source);
                match protocol {
                    SetupProtocol::Imap => session.imap = ProtocolState::Failed(view.cause),
                    SetupProtocol::Smtp => session.smtp = ProtocolState::Failed(view.cause),
                }
                session.failures.set(protocol, view);
            }
        }
        session.settle_phase();
        session.announcement = Some(session.row_group_label(protocol));
        Task::none()
    }

    pub(super) fn handle_onboarding_save_completed(
        &mut self,
        attempt: u64,
        result: Result<AccountSummary, mail_core::error::CoreError>,
    ) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.step != Step::Connection
            || session.phase != ConnectionPhase::Saving
            || attempt != session.save_attempt_id
        {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if self.snapshot.settings.default_account_id.is_none() {
                    self.snapshot.settings.default_account_id = Some(summary.account_id.clone());
                }
                if !self
                    .snapshot
                    .accounts
                    .iter()
                    .any(|acct| acct.account_id == summary.account_id)
                {
                    self.snapshot.accounts.push(summary.clone());
                }
                session.saved_account = Some(summary.account_id.clone());
                session.phase = ConnectionPhase::Ready;
                session.failures.clear();
                session.save_failure = None;
                session.step = Step::Done;
                session.announcement = Some(session.progress().value_text);
                let focus = session.entry_focus();
                let reload = self.reload_snapshot_task();
                Task::batch([self.apply_onboarding_focus(focus), reload])
            }
            Err(error) => {
                let Some(request) = session.prepared_request.clone() else {
                    return Task::none();
                };
                let classified = classify_save_failure(
                    &error,
                    &request,
                    session.imap_password_source,
                    session.smtp_password_source,
                );
                match classified {
                    SaveFailure::Layer(view) => {
                        session.phase = ConnectionPhase::SaveFailed;
                        session.failures.clear();
                        session.announcement = Some(format!(
                            "{} {}",
                            copy::save_layer_sentence(view.layer),
                            copy::SAVE_NOT_SAVED
                        ));
                        session.save_failure = Some(view);
                    }
                    SaveFailure::Reverify { rows, views } => {
                        session.failures.clear();
                        session.save_failure = None;
                        for (protocol, view) in rows.iter().zip(views) {
                            match protocol {
                                SetupProtocol::Imap => {
                                    session.imap = ProtocolState::Failed(view.cause);
                                }
                                SetupProtocol::Smtp => {
                                    session.smtp = ProtocolState::Failed(view.cause);
                                }
                            }
                            session.failures.set(*protocol, view);
                        }
                        session.phase = ConnectionPhase::Failed;
                        session.announcement = Some(format!(
                            "{} {}",
                            session
                                .failures
                                .first()
                                .map(|view| copy::failure_sentence(&view.message))
                                .unwrap_or_else(|| copy::RETRY.to_owned()),
                            copy::SAVE_NOT_SAVED
                        ));
                    }
                    SaveFailure::Field(field, message) => {
                        session.failures.clear();
                        session.save_failure = None;
                        session.phase = ConnectionPhase::Failed;
                        session.field_errors.set(field, message.clone());
                        session.prepared_request = None;
                        session.connection_attempt_id =
                            session.connection_attempt_id.wrapping_add(1);
                        if field.is_custom_server_field() {
                            session.step = Step::Provider;
                            session.provider_view = ProviderView::CustomServers;
                            session.custom.advanced_open = true;
                        } else {
                            session.step = Step::Email;
                        }
                        session.announcement = Some(copy::failure_sentence(&message));
                        let focus = session::focus_for_custom_field(field);
                        return self.apply_onboarding_focus(focus);
                    }
                }
                Task::none()
            }
        }
    }

    pub(super) fn handle_onboarding_inbox_pressed(&mut self) -> Task<Message> {
        let Some(session) = self.onboarding.as_mut() else {
            return Task::none();
        };
        if session.step != Step::Done {
            return Task::none();
        }
        let Some(account_id) = session.saved_account.clone() else {
            return Task::none();
        };
        self.mailbox.scope = MailboxScope::Account(account_id);
        self.mailbox.folder = StandardFolder::Inbox;
        self.mailbox.search_query.clear();
        self.mailbox.unread_only = false;
        self.mailbox.starred_only = false;
        self.mailbox.floating_menu = None;
        self.mailbox.current_page = 0;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.page = Default::default();
        self.mailbox.draft_page = Default::default();
        self.mailbox.page_loaded = false;
        self.mailbox.page_loading = false;
        self.mailbox.draft_page_loaded = false;
        self.mailbox.draft_page_loading = false;
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
        self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        self.mailbox.clear_row_interactions();
        self.mailbox.heading_focused = true;
        self.onboarding = None;
        self.surface_focus = Some(SurfaceFocus::Mailbox(MailboxFocus::Folder));
        self.restored_focus = None;
        self.surface = ActiveSurface::MailboxList;
        self.reload_mailbox_data_task()
    }
}
