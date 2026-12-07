//! In-memory Onboarding session: modes, steps, local validation, and request build.

use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountSummary, AddAccountRequest, ProviderKind, TlsMode, consumer_domain_hint,
    derive_sender_identity, is_duplicate_account, validate_account_request, validate_email_address,
    validate_host, validate_sender_identity_input,
};
use mail_core::presets::preset_for;
use mail_core::service::SetupProtocol;

use super::copy;
use super::failure::{
    FailureMessage, PasswordSource, SaveFailureView, SetupCause, SetupFailureView, SetupField,
    classify_validation_error,
};
use crate::app::focus::OnboardingFocus;

/// Five-step first run or four-step add-account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    FirstRun,
    AddAccount,
}

/// Surface that opened an Add Account session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntrySurface {
    ColdLaunch,
    AvatarAdd,
    PreferencesAdd,
}

/// Canonical onboarding step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Provider,
    Email,
    Connection,
    Done,
}

/// Provider step presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderView {
    Tiles,
    CustomServers,
}

/// Connection step phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPhase {
    Testing,
    Ready,
    Failed,
    Saving,
    SaveFailed,
}

/// One protocol row state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolState {
    Checking,
    Verified,
    Failed(SetupCause),
}

/// Copy-button state inside the password help modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyState {
    Idle,
    Copied,
}

/// Open help modal variant plus the trigger whose focus must return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpState {
    pub mode: HelpMode,
    pub trigger: HelpTrigger,
}

/// Help modal variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpMode {
    Provider,
    Password(ProviderKind),
    Error(SetupFailureView),
    Save(super::failure::SaveLayer),
}

/// Control that opened the help modal.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpTrigger {
    ProviderHelp,
    PasswordHelp,
    RowHelp(SetupProtocol),
    SaveHelp,
}

impl HelpTrigger {
    /// Focus target restored when the modal closes.
    pub fn focus_target(self) -> OnboardingFocus {
        match self {
            Self::ProviderHelp => OnboardingFocus::ProviderHelp,
            Self::PasswordHelp => OnboardingFocus::PasswordHelp,
            Self::RowHelp(protocol) => OnboardingFocus::RowHelp(protocol),
            Self::SaveHelp => OnboardingFocus::SaveHelp,
        }
    }
}

/// Custom provider server sub-state draft.
#[derive(Debug, Clone)]
pub struct CustomDraft {
    pub imap_host: String,
    pub smtp_host: String,
    pub imap_port: String,
    pub smtp_port: String,
    pub imap_tls: TlsMode,
    pub smtp_tls: TlsMode,
    pub imap_username_override: String,
    pub smtp_username_override: String,
    pub imap_password_override: SecretString,
    pub smtp_password_override: SecretString,
    pub imap_password_visible: bool,
    pub smtp_password_visible: bool,
    pub advanced_open: bool,
}

impl Default for CustomDraft {
    fn default() -> Self {
        let preset = preset_for(ProviderKind::Custom);
        Self {
            imap_host: String::new(),
            smtp_host: String::new(),
            imap_port: preset.imap_port.to_string(),
            smtp_port: preset.smtp_port.to_string(),
            imap_tls: preset.imap_tls_mode,
            smtp_tls: preset.smtp_tls_mode,
            imap_username_override: String::new(),
            smtp_username_override: String::new(),
            imap_password_override: SecretString::new(String::new()),
            smtp_password_override: SecretString::new(String::new()),
            imap_password_visible: false,
            smtp_password_visible: false,
            advanced_open: false,
        }
    }
}

/// Per-field local validation state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldErrors {
    pub email: Option<FailureMessage>,
    pub password: Option<FailureMessage>,
    pub imap_host: Option<FailureMessage>,
    pub smtp_host: Option<FailureMessage>,
    pub imap_port: Option<FailureMessage>,
    pub smtp_port: Option<FailureMessage>,
    pub imap_tls: Option<FailureMessage>,
    pub smtp_tls: Option<FailureMessage>,
    pub imap_username: Option<FailureMessage>,
    pub smtp_username: Option<FailureMessage>,
    pub imap_password: Option<FailureMessage>,
    pub smtp_password: Option<FailureMessage>,
}

impl FieldErrors {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn clear_custom(&mut self) {
        self.imap_host = None;
        self.smtp_host = None;
        self.imap_port = None;
        self.smtp_port = None;
        self.imap_tls = None;
        self.smtp_tls = None;
        self.imap_username = None;
        self.smtp_username = None;
        self.imap_password = None;
        self.smtp_password = None;
    }

    pub fn set(&mut self, field: SetupField, message: FailureMessage) {
        match field {
            SetupField::Email => self.email = Some(message),
            SetupField::Password => self.password = Some(message),
            SetupField::ImapHost => self.imap_host = Some(message),
            SetupField::SmtpHost => self.smtp_host = Some(message),
            SetupField::ImapPort => self.imap_port = Some(message),
            SetupField::SmtpPort => self.smtp_port = Some(message),
            SetupField::ImapTls => self.imap_tls = Some(message),
            SetupField::SmtpTls => self.smtp_tls = Some(message),
            SetupField::ImapUsername => self.imap_username = Some(message),
            SetupField::SmtpUsername => self.smtp_username = Some(message),
            SetupField::ImapPassword => self.imap_password = Some(message),
            SetupField::SmtpPassword => self.smtp_password = Some(message),
        }
    }

    pub fn get(&self, field: SetupField) -> Option<&FailureMessage> {
        match field {
            SetupField::Email => self.email.as_ref(),
            SetupField::Password => self.password.as_ref(),
            SetupField::ImapHost => self.imap_host.as_ref(),
            SetupField::SmtpHost => self.smtp_host.as_ref(),
            SetupField::ImapPort => self.imap_port.as_ref(),
            SetupField::SmtpPort => self.smtp_port.as_ref(),
            SetupField::ImapTls => self.imap_tls.as_ref(),
            SetupField::SmtpTls => self.smtp_tls.as_ref(),
            SetupField::ImapUsername => self.imap_username.as_ref(),
            SetupField::SmtpUsername => self.smtp_username.as_ref(),
            SetupField::ImapPassword => self.imap_password.as_ref(),
            SetupField::SmtpPassword => self.smtp_password.as_ref(),
        }
    }
}

/// Per-protocol mapped failures for the current Connection attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionFailures {
    pub imap: Option<SetupFailureView>,
    pub smtp: Option<SetupFailureView>,
}

impl ConnectionFailures {
    pub fn clear(&mut self) {
        self.imap = None;
        self.smtp = None;
    }

    pub fn for_protocol(&self, protocol: SetupProtocol) -> Option<&SetupFailureView> {
        match protocol {
            SetupProtocol::Imap => self.imap.as_ref(),
            SetupProtocol::Smtp => self.smtp.as_ref(),
        }
    }

    /// First failed row, IMAP before SMTP, for the single quiet `Edit details` action.
    pub fn first(&self) -> Option<&SetupFailureView> {
        self.imap.as_ref().or(self.smtp.as_ref())
    }

    pub fn set(&mut self, protocol: SetupProtocol, view: SetupFailureView) {
        match protocol {
            SetupProtocol::Imap => self.imap = Some(view),
            SetupProtocol::Smtp => self.smtp = Some(view),
        }
    }
}

/// Where a blocked Continue must send focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// A field on the current step.
    Field(SetupField),
    /// A Custom server field owned by the Provider step.
    ProviderField(SetupField),
}

/// One in-memory Onboarding run. Never persisted and never resumed.
#[derive(Debug, Clone)]
pub struct OnboardingSession {
    pub mode: SessionMode,
    /// Where the Add Account session was opened from (recorded, not routed).
    #[allow(dead_code)]
    pub entry: EntrySurface,
    pub step: Step,
    pub provider: ProviderKind,
    pub provider_view: ProviderView,
    pub custom: CustomDraft,
    pub email: String,
    pub password: SecretString,
    pub password_visible: bool,
    pub email_touched: bool,
    pub field_errors: FieldErrors,
    pub prepared_request: Option<AddAccountRequest>,
    pub connection_attempt_id: u64,
    pub imap: ProtocolState,
    pub smtp: ProtocolState,
    pub phase: ConnectionPhase,
    pub save_attempt_id: u64,
    pub failures: ConnectionFailures,
    pub save_failure: Option<SaveFailureView>,
    pub help: Option<HelpState>,
    pub copy_state: CopyState,
    pub imap_password_source: PasswordSource,
    pub smtp_password_source: PasswordSource,
    pub saved_account: Option<AccountId>,
    /// Last polite live message; the views announce it exactly once per change.
    pub announcement: Option<String>,
}

impl OnboardingSession {
    pub fn new(mode: SessionMode, entry: EntrySurface) -> Self {
        Self {
            mode,
            entry,
            step: match mode {
                SessionMode::FirstRun => Step::Welcome,
                SessionMode::AddAccount => Step::Provider,
            },
            provider: ProviderKind::ICloud,
            provider_view: ProviderView::Tiles,
            custom: CustomDraft::default(),
            email: String::new(),
            password: SecretString::new(String::new()),
            password_visible: false,
            email_touched: false,
            field_errors: FieldErrors::default(),
            prepared_request: None,
            connection_attempt_id: 0,
            imap: ProtocolState::Checking,
            smtp: ProtocolState::Checking,
            phase: ConnectionPhase::Testing,
            save_attempt_id: 0,
            failures: ConnectionFailures::default(),
            save_failure: None,
            help: None,
            copy_state: CopyState::Idle,
            imap_password_source: PasswordSource::Primary,
            smtp_password_source: PasswordSource::Primary,
            saved_account: None,
            announcement: None,
        }
    }

    fn step_list(&self) -> &'static [Step] {
        match self.mode {
            SessionMode::FirstRun => &[
                Step::Welcome,
                Step::Provider,
                Step::Email,
                Step::Connection,
                Step::Done,
            ],
            SessionMode::AddAccount => &[Step::Provider, Step::Email, Step::Connection, Step::Done],
        }
    }

    pub fn total(&self) -> u8 {
        self.step_list().len() as u8
    }

    pub fn step_index(&self) -> u8 {
        self.step_list()
            .iter()
            .position(|step| *step == self.step)
            .map(|index| index as u8 + 1)
            .unwrap_or(1)
    }

    pub fn step_name(&self) -> &'static str {
        match self.step {
            Step::Welcome => "Welcome",
            Step::Provider => "Provider",
            Step::Email => "Email",
            Step::Connection => "Connection",
            Step::Done => "Done",
        }
    }

    pub fn is_saving(&self) -> bool {
        self.step == Step::Connection && self.phase == ConnectionPhase::Saving
    }

    /// Trimmed login email shown on Done; never a Custom SMTP username override.
    pub fn done_address(&self) -> &str {
        self.email.trim()
    }

    /// Deterministic focus target for the current step or open modal.
    pub fn entry_focus(&self) -> OnboardingFocus {
        if self.help.is_some() {
            return OnboardingFocus::HelpClose;
        }
        match self.step {
            Step::Welcome | Step::Done => OnboardingFocus::Primary,
            Step::Provider => match self.provider_view {
                ProviderView::CustomServers => OnboardingFocus::ImapHost,
                ProviderView::Tiles => OnboardingFocus::ProviderTile(self.provider),
            },
            Step::Email => OnboardingFocus::Email,
            Step::Connection => OnboardingFocus::StatusRegion,
        }
    }

    /// Advisory mismatch chip target: a different known consumer preset only.
    pub fn mismatch_hint(&self) -> Option<ProviderKind> {
        if !self.email_touched || self.provider == ProviderKind::Custom {
            return None;
        }
        let hint = consumer_domain_hint(&self.email)?;
        (hint != self.provider).then_some(hint)
    }

    /// Trimmed, non-empty Advanced IMAP password override.
    pub fn imap_override(&self) -> Option<String> {
        trimmed_override(&self.custom.imap_password_override)
    }

    /// Trimmed, non-empty Advanced SMTP password override.
    pub fn smtp_override(&self) -> Option<String> {
        trimmed_override(&self.custom.smtp_password_override)
    }

    /// Returns `true` while the step 3 password still supplies a protocol.
    pub fn primary_required(&self) -> bool {
        !(self.provider == ProviderKind::Custom
            && self.imap_override().is_some()
            && self.smtp_override().is_some())
    }

    /// Visible primary label for the current step and phase.
    pub fn primary_label(&self) -> &'static str {
        match self.step {
            Step::Welcome => copy::START,
            Step::Provider | Step::Email => copy::CONTINUE,
            Step::Done => copy::INBOX,
            Step::Connection => match self.phase {
                ConnectionPhase::Testing => copy::TESTING,
                ConnectionPhase::Ready => copy::CONTINUE,
                ConnectionPhase::Failed | ConnectionPhase::SaveFailed => copy::RETRY,
                ConnectionPhase::Saving => copy::SAVING,
            },
        }
    }

    /// Returns `true` while the primary is disabled and busy.
    pub fn primary_busy(&self) -> bool {
        self.step == Step::Connection
            && matches!(
                self.phase,
                ConnectionPhase::Testing | ConnectionPhase::Saving
            )
    }

    /// Returns `true` when the primary accepts activation.
    pub fn primary_enabled(&self) -> bool {
        !self.primary_busy()
    }

    /// Clears the prepared request and any connection progress when leaving Connection.
    pub fn leave_connection(&mut self) {
        self.connection_attempt_id = self.connection_attempt_id.wrapping_add(1);
        self.prepared_request = None;
        self.failures.clear();
        self.save_failure = None;
        self.imap = ProtocolState::Checking;
        self.smtp = ProtocolState::Checking;
        self.phase = ConnectionPhase::Testing;
    }

    /// Recomputes `phase` from the two row states.
    pub fn settle_phase(&mut self) {
        if matches!(self.imap, ProtocolState::Checking)
            || matches!(self.smtp, ProtocolState::Checking)
        {
            self.phase = ConnectionPhase::Testing;
        } else if self.imap == ProtocolState::Verified && self.smtp == ProtocolState::Verified {
            self.phase = ConnectionPhase::Ready;
        } else {
            self.phase = ConnectionPhase::Failed;
        }
    }

    pub fn failed_protocols(&self) -> Vec<SetupProtocol> {
        let mut failed = Vec::new();
        if matches!(self.imap, ProtocolState::Failed(_)) {
            failed.push(SetupProtocol::Imap);
        }
        if matches!(self.smtp, ProtocolState::Failed(_)) {
            failed.push(SetupProtocol::Smtp);
        }
        failed
    }

    /// Validates the Custom server sub-state in deterministic focus order.
    pub fn validate_custom(&mut self) -> Option<SetupField> {
        let mut errors: Vec<(SetupField, FailureMessage)> = Vec::new();

        let imap_host = self.custom.imap_host.trim();
        if imap_host.is_empty() || validate_host(imap_host).is_err() {
            errors.push((
                SetupField::ImapHost,
                FailureMessage::ServerValidation(SetupField::ImapHost),
            ));
        }
        let smtp_host = self.custom.smtp_host.trim();
        if smtp_host.is_empty() || validate_host(smtp_host).is_err() {
            errors.push((
                SetupField::SmtpHost,
                FailureMessage::ServerValidation(SetupField::SmtpHost),
            ));
        }
        if parse_port(&self.custom.imap_port).is_none() {
            errors.push((
                SetupField::ImapPort,
                FailureMessage::ServerValidation(SetupField::ImapPort),
            ));
        }
        if parse_port(&self.custom.smtp_port).is_none() {
            errors.push((
                SetupField::SmtpPort,
                FailureMessage::ServerValidation(SetupField::SmtpPort),
            ));
        }
        if invalid_username(&self.custom.imap_username_override) {
            errors.push((
                SetupField::ImapUsername,
                FailureMessage::ServerValidation(SetupField::ImapUsername),
            ));
        }
        if invalid_username(&self.custom.smtp_username_override) {
            errors.push((
                SetupField::SmtpUsername,
                FailureMessage::ServerValidation(SetupField::SmtpUsername),
            ));
        }
        if invalid_override(&self.custom.imap_password_override) {
            errors.push((
                SetupField::ImapPassword,
                FailureMessage::ImapPasswordValidation,
            ));
        }
        if invalid_override(&self.custom.smtp_password_override) {
            errors.push((
                SetupField::SmtpPassword,
                FailureMessage::SmtpPasswordValidation,
            ));
        }

        self.field_errors.clear_custom();
        for (field, message) in &errors {
            self.field_errors.set(*field, message.clone());
        }
        errors.first().map(|(field, _)| *field)
    }

    /// Advances from Provider to Email, validating the Custom sub-state first.
    pub fn continue_from_provider(&mut self) -> Result<(), Gate> {
        if self.provider == ProviderKind::Custom {
            // Server fields exist only in the Custom sub-state; never focus an unrendered host.
            self.provider_view = ProviderView::CustomServers;
            if let Some(field) = self.validate_custom() {
                if is_advanced_field(field) {
                    self.custom.advanced_open = true;
                }
                return Err(Gate::ProviderField(field));
            }
        }
        self.field_errors.clear_custom();
        self.step = Step::Email;
        Ok(())
    }

    /// Validates step 3 and builds the fixed prepared request.
    pub fn continue_from_email(
        &mut self,
        accounts: &[AccountSummary],
    ) -> Result<AddAccountRequest, Gate> {
        self.field_errors.clear();

        let email = self.email.trim().to_owned();
        if validate_email_address(&email).is_err() {
            self.field_errors.email = Some(FailureMessage::EmailValidation);
            return Err(Gate::Field(SetupField::Email));
        }
        if is_duplicate_account(&email, accounts) {
            self.field_errors.email = Some(FailureMessage::DuplicateAccount);
            return Err(Gate::Field(SetupField::Email));
        }

        let primary = self.password.expose_secret().trim().to_owned();
        // Advanced overrides are Custom-only; a preset must never send a hidden override.
        let imap_override = if self.provider == ProviderKind::Custom {
            self.imap_override()
        } else {
            None
        };
        let smtp_override = if self.provider == ProviderKind::Custom {
            self.smtp_override()
        } else {
            None
        };
        let imap_from_override = imap_override.is_some();
        let smtp_from_override = smtp_override.is_some();
        let fallback_used = self.primary_required();

        if primary.is_empty() && fallback_used {
            self.field_errors.password = Some(FailureMessage::PasswordValidation);
            return Err(Gate::Field(SetupField::Password));
        }
        if fallback_used && SecretString::new(primary.clone()).validate().is_err() {
            self.field_errors.password = Some(FailureMessage::PasswordValidation);
            return Err(Gate::Field(SetupField::Password));
        }

        if self.provider == ProviderKind::Custom
            && let Some(field) = self.validate_custom()
        {
            return Err(Gate::ProviderField(field));
        }

        let (display_name, from_email) = derive_sender_identity(&email);
        if validate_sender_identity_input(&display_name, &from_email).is_err() {
            self.field_errors.email = Some(FailureMessage::EmailValidation);
            return Err(Gate::Field(SetupField::Email));
        }

        let preset = preset_for(self.provider);
        let custom = self.provider == ProviderKind::Custom;
        let (imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls) = if custom {
            (
                self.custom.imap_host.trim().to_owned(),
                parse_port(&self.custom.imap_port).unwrap_or(preset.imap_port),
                self.custom.imap_tls,
                self.custom.smtp_host.trim().to_owned(),
                parse_port(&self.custom.smtp_port).unwrap_or(preset.smtp_port),
                self.custom.smtp_tls,
            )
        } else {
            (
                preset.imap_host.to_owned(),
                preset.imap_port,
                preset.imap_tls_mode,
                preset.smtp_host.to_owned(),
                preset.smtp_port,
                preset.smtp_tls_mode,
            )
        };

        let imap_username = if custom {
            non_empty_or(&self.custom.imap_username_override, &email)
        } else {
            email.clone()
        };
        let smtp_username = if custom {
            non_empty_or(&self.custom.smtp_username_override, &email)
        } else {
            email.clone()
        };

        let request = AddAccountRequest {
            provider_kind: self.provider,
            display_name,
            from_email,
            imap_host,
            imap_port,
            imap_tls_mode: imap_tls,
            imap_username,
            imap_password: SecretString::new(imap_override.unwrap_or_else(|| primary.clone())),
            smtp_host,
            smtp_port,
            smtp_tls_mode: smtp_tls,
            smtp_username,
            smtp_password: SecretString::new(smtp_override.unwrap_or_else(|| primary.clone())),
        };

        if let Err(error) = validate_account_request(&request) {
            let Some((field, message)) = classify_validation_error(&error, &request) else {
                self.field_errors.password = Some(FailureMessage::PasswordValidation);
                return Err(Gate::Field(SetupField::Password));
            };
            self.field_errors.set(field, message);
            return Err(if field.is_custom_server_field() && custom {
                Gate::ProviderField(field)
            } else {
                Gate::Field(field)
            });
        }

        self.imap_password_source = if imap_from_override {
            PasswordSource::Override
        } else {
            PasswordSource::Primary
        };
        self.smtp_password_source = if smtp_from_override {
            PasswordSource::Override
        } else {
            PasswordSource::Primary
        };
        self.prepared_request = Some(request.clone());
        Ok(request)
    }

    /// Routes a failure's quiet `Edit details` action to the field that can fix it.
    pub fn edit_details(&mut self) -> Option<OnboardingFocus> {
        let failure = self.failures.first()?.clone();
        let field = failure.action.edit?;
        self.leave_connection();
        self.announcement = Some(copy::failure_sentence(&failure.message));

        match field {
            SetupField::Email => {
                self.step = Step::Email;
                self.field_errors.email = Some(copy::failure_message_for_field(field));
                Some(OnboardingFocus::Email)
            }
            SetupField::Password => {
                self.step = Step::Email;
                self.field_errors.password = Some(FailureMessage::PasswordValidation);
                Some(OnboardingFocus::Password)
            }
            other => {
                self.step = Step::Provider;
                self.provider_view = ProviderView::CustomServers;
                self.custom.advanced_open = true;
                self.field_errors
                    .set(other, copy::failure_message_for_field(other));
                Some(focus_for_custom_field(other))
            }
        }
    }
}

fn trimmed_override(secret: &SecretString) -> Option<String> {
    let trimmed = secret.expose_secret().trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn invalid_username(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.chars().any(char::is_control)
}

fn invalid_override(secret: &SecretString) -> bool {
    let trimmed = secret.expose_secret().trim();
    !trimmed.is_empty() && SecretString::new(trimmed).validate().is_err()
}

fn parse_port(raw: &str) -> Option<u16> {
    let port: u16 = raw.trim().parse().ok()?;
    (port != 0).then_some(port)
}

fn is_advanced_field(field: SetupField) -> bool {
    !matches!(
        field,
        SetupField::Email | SetupField::Password | SetupField::ImapHost | SetupField::SmtpHost
    )
}

/// Deterministic focus target for one Custom server field.
pub fn focus_for_custom_field(field: SetupField) -> OnboardingFocus {
    match field {
        SetupField::ImapHost => OnboardingFocus::ImapHost,
        SetupField::SmtpHost => OnboardingFocus::SmtpHost,
        SetupField::ImapPort => OnboardingFocus::ImapPort,
        SetupField::SmtpPort => OnboardingFocus::SmtpPort,
        SetupField::ImapTls => OnboardingFocus::ImapTls(TlsMode::ImplicitTls),
        SetupField::SmtpTls => OnboardingFocus::SmtpTls(TlsMode::ImplicitTls),
        SetupField::ImapUsername => OnboardingFocus::ImapUsername,
        SetupField::SmtpUsername => OnboardingFocus::SmtpUsername,
        SetupField::ImapPassword => OnboardingFocus::ImapPassword,
        SetupField::SmtpPassword => OnboardingFocus::SmtpPassword,
        SetupField::Email => OnboardingFocus::Email,
        SetupField::Password => OnboardingFocus::Password,
    }
}
