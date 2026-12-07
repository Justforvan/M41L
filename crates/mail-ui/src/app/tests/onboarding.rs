//! Story 6-1: Onboarding v2 state, copy, accessibility, and landing tests.
//!
//! Iced 0.14 has no native UIA tree, so every accessibility assertion is made against the
//! widget-contract model in `onboarding::a11y`. No screen-reader pass is claimed.

use std::sync::Arc;

use iced::Task;
use mail_core::credentials::SecretString;
use mail_core::domain::{
    AppSnapshot, MailboxScope, ProviderKind, StandardFolder, ThreadListPage, TlsMode,
};
use mail_core::error::CoreError;
use mail_core::service::{CoreHandle, SetupProtocol};

use super::{boot_controllable_test_core, drive_all_tasks, dummy_account, pending_sync_account};
use crate::app::focus::{MailboxFocus, OnboardingFocus, SurfaceFocus};
use crate::app::onboarding::{
    ConnectionPhase, CopyState, FailureMessage, FailurePrimary, HelpLink, HelpMode, HelpTrigger,
    ModalKind, OnboardingSession, PasswordSource, ProtocolState, ProviderView, SaveFailure,
    SaveLayer, SessionMode, SetupCause, SetupField, Step, classify_save_failure,
    classify_test_failure, copy,
};
use crate::app::{ActiveSurface, AppState, Message};

type Harness = (
    std::path::PathBuf,
    Arc<super::MockImap>,
    Arc<super::MockSmtp>,
    Arc<CoreHandle>,
    AppState,
    Arc<mail_core::credentials::InMemoryCredentialStore>,
);

async fn first_run(label: &str) -> Harness {
    let (root, _paths, creds, imap, smtp, core) =
        boot_controllable_test_core(label, Ok(()), Ok(())).await;
    let snapshot = core.snapshot().await.expect("snapshot");
    let (state, _) = AppState::new(Arc::clone(&core), snapshot);
    (root, imap, smtp, core, state, creds)
}

async fn add_account(label: &str) -> Harness {
    let (root, _paths, creds, imap, smtp, core) =
        boot_controllable_test_core(label, Ok(()), Ok(())).await;
    let mut snapshot = core.snapshot().await.expect("snapshot");
    snapshot.accounts = vec![dummy_account()];
    let (state, _) = AppState::new(Arc::clone(&core), snapshot);
    (root, imap, smtp, core, state, creds)
}

async fn shutdown(root: std::path::PathBuf, core: Arc<CoreHandle>) {
    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(root);
}

fn session(state: &AppState) -> &OnboardingSession {
    state.onboarding.as_ref().expect("onboarding session")
}

fn apply(state: &mut AppState, message: Message) {
    let _ = state.update(message);
}

fn press(state: &mut AppState) -> Task<Message> {
    state.update(Message::OnboardingPrimaryPressed)
}

fn focus(state: &AppState) -> Option<OnboardingFocus> {
    match state.surface_focus.as_ref()? {
        SurfaceFocus::Onboarding(target) => Some(target.clone()),
        _ => None,
    }
}

/// Welcome -> Provider.
fn to_provider(state: &mut AppState) {
    let _ = press(state);
    assert_eq!(session(state).step, Step::Provider);
}

/// Provider tiles -> Email.
fn to_email(state: &mut AppState) {
    let _ = press(state);
    assert_eq!(session(state).step, Step::Email);
}

fn fill_email(state: &mut AppState, email: &str, password: &str) {
    apply(state, Message::OnboardingEmailChanged(String::from(email)));
    apply(
        state,
        Message::OnboardingPasswordChanged(SecretString::new(String::from(password))),
    );
}

fn custom_hosts(state: &mut AppState, imap: &str, smtp: &str) {
    apply(
        state,
        Message::OnboardingCustomHostChanged(SetupProtocol::Imap, String::from(imap)),
    );
    apply(
        state,
        Message::OnboardingCustomHostChanged(SetupProtocol::Smtp, String::from(smtp)),
    );
}

/// Email -> Connection, then settles both rows directly.
fn to_connection(state: &mut AppState, imap: Result<(), CoreError>, smtp: Result<(), CoreError>) {
    let task = press(state);
    assert!(task.units() > 0, "Connection entry must launch both probes");
    assert_eq!(session(state).step, Step::Connection);
    assert_eq!(focus(state), Some(OnboardingFocus::StatusRegion));
    let attempt = session(state).connection_attempt_id;
    apply(
        state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, imap),
    );
    apply(
        state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, smtp),
    );
}

fn ready_connection(state: &mut AppState) {
    to_connection(state, Ok(()), Ok(()));
    assert_eq!(session(state).phase, ConnectionPhase::Ready);
}

fn auth_error(host: &str) -> CoreError {
    CoreError::AuthRejected {
        host: String::from(host),
        port: 993,
    }
}

/// Onboarding save that lands on Done with `summary`.
fn save_to_done(state: &mut AppState, summary: mail_core::domain::AccountSummary) {
    let task = press(state);
    assert_eq!(task.units(), 1, "exactly one add_account task");
    let attempt = session(state).save_attempt_id;
    apply(
        state,
        Message::OnboardingSaveCompleted(attempt, Ok(summary)),
    );
    assert_eq!(session(state).step, Step::Done);
}

// ---------------------------------------------------------------------------
// Modes and progress
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_first_run_uses_five_steps() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-first-run").await;
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    let current = session(&state);
    assert_eq!(current.mode, SessionMode::FirstRun);
    assert_eq!(current.step, Step::Welcome);
    assert_eq!(current.step_index(), 1);
    assert_eq!(current.total(), 5);
    assert!(current.welcome_present());
    assert_eq!(focus(&state), Some(OnboardingFocus::Primary));
    assert!(state.view_error_banner().is_none());
    let _ = state.view();

    // The step order is Welcome, Provider, Email, Connection, Done and never a sixth.
    to_provider(&mut state);
    to_email(&mut state);
    assert_eq!(session(&state).step_index(), 3);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    assert_eq!(session(&state).step_index(), 4);
    save_to_done(&mut state, dummy_account());
    assert_eq!(session(&state).step_index(), 5);
    assert_eq!(session(&state).total(), 5);
    shutdown(root, core).await;
    let _ = (imap, smtp);
}

#[tokio::test]
async fn onboarding_add_account_uses_four_steps_without_welcome() {
    let (root, _imap, _smtp, core, mut state, _creds) = add_account("onb-add").await;
    assert_eq!(state.surface, ActiveSurface::MailboxList);

    apply(&mut state, Message::OpenPreferences);
    apply(&mut state, Message::OpenAddAccount);
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    let current = session(&state);
    assert_eq!(current.mode, SessionMode::AddAccount);
    assert_eq!(current.step, Step::Provider);
    assert_eq!(current.step_index(), 1);
    assert_eq!(current.total(), 4);
    assert!(!current.welcome_present());
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::ProviderTile(ProviderKind::ICloud))
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_progressbar_semantics() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-progress").await;
    let progress = session(&state).progress();
    assert_eq!(progress.group_label, "Setup progress");
    assert_eq!(progress.min, 1);
    assert_eq!(progress.max, 5);
    assert_eq!(progress.now, 1);
    assert_eq!(progress.segments, 5);
    assert_eq!(progress.filled, 1);
    assert_eq!(progress.value_text, "Step 1 of 5, Welcome");
    assert!(!progress.focusable, "progress segments are aria-hidden");

    to_provider(&mut state);
    assert_eq!(
        session(&state).progress().value_text,
        "Step 2 of 5, Provider"
    );
    to_email(&mut state);
    assert_eq!(session(&state).progress().value_text, "Step 3 of 5, Email");
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    assert_eq!(
        session(&state).progress().value_text,
        "Step 4 of 5, Connection"
    );
    save_to_done(&mut state, dummy_account());
    assert_eq!(session(&state).progress().value_text, "Step 5 of 5, Done");
    assert_eq!(session(&state).progress().filled, 5);

    // AddAccount: four segments, never a sixth.
    apply(&mut state, Message::OpenPreferences);
    apply(&mut state, Message::OpenAddAccount);
    let progress = session(&state).progress();
    assert_eq!(progress.max, 4);
    assert_eq!(progress.segments, 4);
    assert_eq!(progress.now, 1);
    assert_eq!(progress.value_text, "Step 1 of 4, Provider");
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_custom_substate_keeps_provider_segment() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-custom-segment").await;
    to_provider(&mut state);
    let before = session(&state).step_index();
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    let current = session(&state);
    assert_eq!(current.step, Step::Provider);
    assert_eq!(current.step_index(), before);
    assert_eq!(current.provider_view, ProviderView::CustomServers);
    assert_eq!(current.heading(), "Server");
    assert_eq!(current.progress().now, 2);
    assert_eq!(focus(&state), Some(OnboardingFocus::ImapHost));
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_welcome_has_one_action() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-welcome").await;
    let current = session(&state);
    assert_eq!(current.heading(), "Set up your mail");
    assert_eq!(current.primary_label(), "Start");
    assert!(!current.back_available(), "Welcome has no Back");
    assert_eq!(state.onboarding_focus_stops().len(), 1);
    assert_eq!(
        state.onboarding_focus_stops()[0].target,
        SurfaceFocus::Onboarding(OnboardingFocus::Primary)
    );

    // Esc is a no-op on Welcome.
    apply(&mut state, Message::SurfaceEscape);
    assert_eq!(session(&state).step, Step::Welcome);
    // Nothing runs before Start.
    assert_eq!(imap.calls(), 0);
    assert_eq!(smtp.calls(), 0);

    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Provider);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_provider_tiles_preserve_values() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-tiles").await;
    to_provider(&mut state);
    fill_email(&mut state, "alice@example.com", "kept-secret");
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Gmail),
    );
    let current = session(&state);
    assert_eq!(current.provider, ProviderKind::Gmail);
    assert_eq!(current.step, Step::Provider, "selection never advances");
    assert_eq!(current.email, "alice@example.com");
    assert_eq!(current.password.expose_secret(), "kept-secret");

    // Provider help does not change the selection.
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::ProviderHelp),
    );
    assert_eq!(session(&state).provider, ProviderKind::Gmail);
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Provider)
    );
    apply(&mut state, Message::OnboardingCloseHelp);
    assert!(session(&state).help.is_none());

    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Fastmail),
    );
    assert_eq!(session(&state).provider, ProviderKind::Fastmail);
    assert_eq!(session(&state).email, "alice@example.com");
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Custom sub-state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_custom_substate_and_advanced() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-custom").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    let current = session(&state);
    assert_eq!(current.custom.imap_port, "993");
    assert_eq!(current.custom.smtp_port, "587");
    assert_eq!(current.custom.imap_tls, TlsMode::ImplicitTls);
    assert_eq!(current.custom.smtp_tls, TlsMode::RequiredStartTls);
    assert!(!current.custom.advanced_open);

    apply(&mut state, Message::OnboardingToggleAdvanced);
    assert!(session(&state).custom.advanced_open);
    assert!(session(&state).custom.imap_username_override.is_empty());
    assert!(session(&state).imap_override().is_none());
    assert!(!session(&state).custom.imap_password_visible);

    // Advanced fields adopt their full accessible names in visual order.
    assert_eq!(copy::IMAP_USERNAME, "IMAP username");
    assert_eq!(copy::SMTP_USERNAME, "SMTP username");
    assert_eq!(copy::IMAP_PASSWORD, "IMAP password");
    assert_eq!(copy::SMTP_PASSWORD, "SMTP password");
    assert_eq!(
        copy::OPTIONAL_FALLBACK,
        "Optional. Uses the step 3 password when empty."
    );
    assert_eq!(
        [
            copy::IMAP_USERNAME,
            copy::SMTP_USERNAME,
            copy::IMAP_PASSWORD,
            copy::SMTP_PASSWORD,
        ],
        [
            "IMAP username",
            "SMTP username",
            "IMAP password",
            "SMTP password"
        ]
    );
    // The Custom primary password carries the fallback description and, while a protocol still
    // needs it, the required sentence.
    let required = session(&state)
        .password_description()
        .expect("custom description");
    assert!(required.contains(copy::PRIMARY_FALLBACK_DESCRIPTION));
    assert!(required.contains(copy::PRIMARY_OPTIONAL_DESCRIPTION));

    // Eye toggles flip only their own protocol.
    apply(
        &mut state,
        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Imap),
    );
    assert!(session(&state).custom.imap_password_visible);
    assert!(!session(&state).custom.smtp_password_visible);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::ImapPassword),
        "the eye toggle returns focus to its password field"
    );

    // Both overrides set: the primary is optional, so only the fallback sentence remains.
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("imap-secret")),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Smtp,
            SecretString::new(String::from("smtp-secret")),
        ),
    );
    let optional = session(&state)
        .password_description()
        .expect("custom description");
    assert!(optional.contains(copy::PRIMARY_FALLBACK_DESCRIPTION));
    assert!(!optional.contains(copy::PRIMARY_OPTIONAL_DESCRIPTION));

    // The grid icon returns to the tiles and keeps every value.
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    apply(&mut state, Message::OnboardingShowProviderTiles);
    assert_eq!(session(&state).provider_view, ProviderView::Tiles);
    assert_eq!(session(&state).custom.imap_host, "imap.example.com");
    assert_eq!(session(&state).provider, ProviderKind::Custom);
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_custom_validation_blocks_before_network() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-custom-invalid").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    apply(&mut state, Message::OnboardingShowProviderTiles);
    assert_eq!(session(&state).provider_view, ProviderView::Tiles);

    // Continue from the tile grid opens the server sub-state before focusing the IMAP host.
    let blocking = press(&mut state);
    assert_eq!(
        blocking.units(),
        1,
        "blocked Continue moves focus to the first invalid field"
    );
    assert_eq!(
        imap.calls(),
        0,
        "no verifier may run before local validation"
    );
    assert_eq!(smtp.calls(), 0);
    let current = session(&state);
    assert_eq!(current.step, Step::Provider);
    assert_eq!(
        current.provider_view,
        ProviderView::CustomServers,
        "Continue from the grid opens the server sub-state before focusing"
    );
    assert_eq!(focus(&state), Some(OnboardingFocus::ImapHost));
    assert_eq!(
        current.field_errors.get(SetupField::ImapHost).cloned(),
        Some(FailureMessage::ServerValidation(SetupField::ImapHost))
    );
    assert_eq!(
        current.announcement.as_deref(),
        Some("Enter the IMAP server address.")
    );

    // Valid hosts but an out-of-range SMTP port focuses the SMTP port.
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    apply(&mut state, Message::OnboardingToggleAdvanced);
    apply(
        &mut state,
        Message::OnboardingCustomPortChanged(SetupProtocol::Smtp, String::from("70000")),
    );
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Provider);
    assert_eq!(focus(&state), Some(OnboardingFocus::SmtpPort));

    // Control characters in a username override are rejected locally.
    apply(
        &mut state,
        Message::OnboardingCustomPortChanged(SetupProtocol::Smtp, String::from("587")),
    );
    apply(
        &mut state,
        Message::OnboardingCustomUsernameChanged(SetupProtocol::Imap, String::from("bad\nuser")),
    );
    let _ = press(&mut state);
    assert_eq!(focus(&state), Some(OnboardingFocus::ImapUsername));

    // A non-empty invalid password override is marked and focused on step 2.
    apply(
        &mut state,
        Message::OnboardingCustomUsernameChanged(SetupProtocol::Imap, String::new()),
    );
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("bad\0pass")),
        ),
    );
    let _ = press(&mut state);
    assert_eq!(focus(&state), Some(OnboardingFocus::ImapPassword));
    assert_eq!(
        session(&state)
            .field_errors
            .get(SetupField::ImapPassword)
            .cloned(),
        Some(FailureMessage::ImapPasswordValidation)
    );

    // Valid Custom fields advance to Email with zero probe calls.
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::new()),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingCustomPortChanged(SetupProtocol::Imap, String::from("0")),
    );
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Provider);
    apply(
        &mut state,
        Message::OnboardingCustomPortChanged(SetupProtocol::Imap, String::from("993")),
    );
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(imap.calls(), 0);
    assert_eq!(smtp.calls(), 0);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_advanced_password_overrides_are_optional_and_masked() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-overrides").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    apply(&mut state, Message::OnboardingToggleAdvanced);

    // Empty overrides fall back to the step 3 password.
    assert!(session(&state).imap_override().is_none());
    assert!(session(&state).smtp_override().is_none());
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("  ")),
        ),
    );
    assert!(
        session(&state).imap_override().is_none(),
        "blank means fallback"
    );

    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from(" imap-secret ")),
        ),
    );
    assert_eq!(
        session(&state).imap_override().as_deref(),
        Some("imap-secret")
    );
    assert!(session(&state).smtp_override().is_none());

    // Eye toggles are masked by default and name their protocol.
    assert!(!session(&state).custom.imap_password_visible);
    assert!(!session(&state).custom.smtp_password_visible);
    apply(
        &mut state,
        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Imap),
    );
    assert!(session(&state).custom.imap_password_visible);
    assert!(!session(&state).custom.smtp_password_visible);
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_primary_password_optional_when_both_overrides() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-both-overrides").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("imap-secret")),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Smtp,
            SecretString::new(String::from("smtp-secret")),
        ),
    );
    assert!(!session(&state).primary_required());
    to_email(&mut state);
    fill_email(&mut state, "alice@custom.example", "");
    // The Custom password field renders with its fallback/optional description attached.
    let _ = state.view();

    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Connection);
    let request = session(&state).prepared_request.clone().expect("prepared");
    assert_eq!(request.imap_password.expose_secret(), "imap-secret");
    assert_eq!(request.smtp_password.expose_secret(), "smtp-secret");
    assert_eq!(request.imap_username, "alice@custom.example");
    assert_eq!(request.smtp_username, "alice@custom.example");
    assert_eq!(request.from_email, "alice@custom.example");
    assert_eq!(request.display_name, "Alice");
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Email and identity
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_email_fields_by_provider() {
    use crate::app::onboarding::copy;
    for (provider, password_name) in [
        (ProviderKind::ICloud, "App-specific password"),
        (ProviderKind::Fastmail, "Password"),
        (ProviderKind::Gmail, "App password"),
        (ProviderKind::Custom, "Password"),
    ] {
        assert_eq!(copy::password_name(provider), password_name);
    }
    assert_eq!(copy::email_example(ProviderKind::ICloud), "name@icloud.com");
    assert_eq!(copy::email_example(ProviderKind::Gmail), "name@gmail.com");

    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-email-fields").await;
    to_provider(&mut state);
    to_email(&mut state);
    let current = session(&state);
    assert_eq!(current.heading(), "Email");
    assert_eq!(current.primary_label(), "Continue");
    assert_eq!(focus(&state), Some(OnboardingFocus::Email));
    assert!(!current.password_visible);
    let labels: Vec<String> = state
        .onboarding_focus_stops()
        .iter()
        .map(|stop| format!("{:?}", stop.target))
        .collect();
    assert!(!labels.iter().any(|label| label.contains("DisplayName")));
    assert!(!labels.iter().any(|label| label.contains("Servers")));
    apply(&mut state, Message::OnboardingTogglePasswordVisibility);
    assert!(session(&state).password_visible);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::Password),
        "the primary eye toggle returns focus to the password field"
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_preset_ignores_hidden_custom_overrides() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-hidden-overrides").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("imap-secret")),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Smtp,
            SecretString::new(String::from("smtp-secret")),
        ),
    );
    assert!(session(&state).imap_override().is_some());

    // Switch back to a preset: the hidden overrides must not reach the request or Edit details.
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::ICloud),
    );
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "typed-primary");
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Connection);
    let request = session(&state).prepared_request.clone().expect("prepared");
    assert_eq!(request.imap_password.expose_secret(), "typed-primary");
    assert_eq!(request.smtp_password.expose_secret(), "typed-primary");
    assert_eq!(
        session(&state).imap_password_source,
        PasswordSource::Primary
    );
    assert_eq!(
        session(&state).smtp_password_source,
        PasswordSource::Primary
    );
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_local_credential_validation() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-local-validation").await;
    to_provider(&mut state);
    to_email(&mut state);

    // Malformed email blocks with focus.
    fill_email(&mut state, "not-an-email", "secret-pass");
    let blocking = press(&mut state);
    assert_eq!(
        blocking.units(),
        1,
        "focus returns to the invalid Email field"
    );
    assert_eq!(imap.calls(), 0);
    assert_eq!(smtp.calls(), 0);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(focus(&state), Some(OnboardingFocus::Email));
    assert_eq!(
        session(&state).field_errors.get(SetupField::Email).cloned(),
        Some(FailureMessage::EmailValidation)
    );

    // Empty password blocks with focus and no network.
    fill_email(&mut state, "alice@example.com", "");
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(focus(&state), Some(OnboardingFocus::Password));

    // A custom-domain login is accepted for a preset: no domain gate.
    fill_email(
        &mut state,
        "alice@custom-domain.example",
        "  pass with spaces  ",
    );
    let launched = press(&mut state);
    assert!(launched.units() > 0);
    assert_eq!(session(&state).step, Step::Connection);
    let request = session(&state).prepared_request.clone().expect("prepared");
    assert_eq!(request.imap_username, "alice@custom-domain.example");
    assert_eq!(request.smtp_username, "alice@custom-domain.example");
    assert_eq!(
        request.imap_password.expose_secret(),
        "pass with spaces",
        "ends are trimmed, internal spaces kept"
    );
    assert_eq!(
        imap.calls(),
        0,
        "probes are UI tasks, not synchronous calls"
    );
    assert_eq!(smtp.calls(), 0);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_provider_domain_policy_is_advisory() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-domain").await;
    to_provider(&mut state);
    to_email(&mut state);

    // Custom domain with iCloud selected: no chip and no local gate.
    fill_email(&mut state, "alice@m41domain.example", "secret-pass");
    assert!(session(&state).mismatch_hint().is_none());
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Connection);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_duplicate_blocks_step() {
    let (root, _imap, _smtp, core, mut state, _creds) = add_account("onb-duplicate").await;
    if let Some(account) = state.snapshot.accounts.first_mut() {
        account.imap_username = String::from("Alice@ICloud.com");
        account.smtp_username = String::from("alice@icloud.com");
    }
    apply(&mut state, Message::OpenPreferences);
    apply(&mut state, Message::OpenAddAccount);
    to_email(&mut state);
    fill_email(&mut state, " ALICE@icloud.COM ", "secret-pass");
    let blocking = press(&mut state);
    assert_eq!(
        blocking.units(),
        1,
        "focus returns to the duplicate Email field"
    );
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(focus(&state), Some(OnboardingFocus::Email));
    assert_eq!(
        session(&state).field_errors.get(SetupField::Email).cloned(),
        Some(FailureMessage::DuplicateAccount)
    );
    assert_eq!(
        crate::app::onboarding::copy::failure_sentence(&FailureMessage::DuplicateAccount),
        "This account is already set up."
    );
    assert_eq!(state.snapshot.accounts.len(), 1);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_mismatch_chip_preserves_values() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-mismatch").await;
    to_provider(&mut state);
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingEmailChanged(String::from("alice@gmail.com")),
    );
    // Before the Email field loses focus no chip is offered.
    assert!(session(&state).mismatch_hint().is_none());
    // Typing the password is the mouse-path blur; no keyboard focus move is needed.
    apply(
        &mut state,
        Message::OnboardingPasswordChanged(SecretString::new(String::from("kept-secret"))),
    );
    assert_eq!(session(&state).mismatch_hint(), Some(ProviderKind::Gmail));
    let stops = state.onboarding_focus_stops();
    let position = |target: OnboardingFocus| {
        stops
            .iter()
            .position(|stop| stop.target == SurfaceFocus::Onboarding(target.clone()))
            .expect("stop")
    };
    let email = position(OnboardingFocus::Email);
    let chip = position(OnboardingFocus::MismatchChip(ProviderKind::Gmail));
    let password = position(OnboardingFocus::Password);
    assert!(email < chip && chip < password, "chip follows visual order");

    apply(&mut state, Message::OnboardingMismatchChipPressed);
    let current = session(&state);
    assert_eq!(current.provider, ProviderKind::Gmail);
    assert_eq!(current.step, Step::Email, "the chip never advances");
    assert_eq!(current.email, "alice@gmail.com");
    assert_eq!(current.password.expose_secret(), "kept-secret");
    assert!(current.mismatch_hint().is_none());

    // Custom never shows the chip.
    apply(&mut state, Message::OnboardingBack);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingEmailChanged(String::from("alice@icloud.com")),
    );
    apply(&mut state, Message::SurfaceFocusMove(1));
    assert!(session(&state).mismatch_hint().is_none());
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_mismatch_chip_appears_on_focus_loss() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-mismatch-blur").await;
    to_provider(&mut state);
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingEmailChanged(String::from("alice@gmail.com")),
    );
    assert!(session(&state).mismatch_hint().is_none());

    // Tab away from Email: the blur marks the field touched and reveals the chip.
    state.surface_focus = Some(SurfaceFocus::Onboarding(OnboardingFocus::Email));
    apply(&mut state, Message::SurfaceFocusMove(1));
    assert_eq!(session(&state).mismatch_hint(), Some(ProviderKind::Gmail));

    // A mouse click-out clears focus and reveals it too.
    if let Some(session) = state.onboarding.as_mut() {
        session.email_touched = false;
    }
    assert!(session(&state).mismatch_hint().is_none());
    state.surface_focus = Some(SurfaceFocus::Onboarding(OnboardingFocus::Email));
    apply(&mut state, Message::SurfaceClearFocus);
    assert_eq!(session(&state).mismatch_hint(), Some(ProviderKind::Gmail));
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Connection: probes, retry, stale results, saving
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_tests_settle_independently() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-settle").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let launched = press(&mut state);
    assert!(launched.units() > 0);
    let current = session(&state);
    assert_eq!(current.imap, ProtocolState::Checking);
    assert_eq!(current.smtp, ProtocolState::Checking);
    assert_eq!(current.phase, ConnectionPhase::Testing);
    assert_eq!(current.primary_label(), "Testing");
    assert!(!current.primary_enabled());
    assert_eq!(focus(&state), Some(OnboardingFocus::StatusRegion));

    // One failure does not hide or settle the other row.
    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Imap,
            Err(auth_error("imap.mail.me.com")),
        ),
    );
    assert_eq!(
        session(&state).imap,
        ProtocolState::Failed(SetupCause::Password)
    );
    assert_eq!(session(&state).smtp, ProtocolState::Checking);
    assert_eq!(session(&state).phase, ConnectionPhase::Testing);

    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    let current = session(&state);
    assert_eq!(current.smtp, ProtocolState::Verified);
    assert_eq!(current.phase, ConnectionPhase::Failed);
    assert_eq!(current.primary_label(), "Retry");
    assert!(current.primary_enabled());
    assert_eq!(
        current.row_group_label(SetupProtocol::Imap),
        "IMAP connection, failed, Password"
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_smtp_only_auth_reclassifies_when_imap_verifies() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-smtp-only").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let launched = press(&mut state);
    assert!(launched.units() > 0);
    let attempt = session(&state).connection_attempt_id;

    // SMTP settles first while IMAP is still Checking; it cannot know IMAP will pass.
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Smtp,
            Err(auth_error("smtp.mail.me.com")),
        ),
    );
    assert_eq!(
        session(&state).smtp,
        ProtocolState::Failed(SetupCause::Password)
    );
    assert_eq!(
        session(&state)
            .failures
            .for_protocol(SetupProtocol::Smtp)
            .map(|failure| failure.message.clone()),
        Some(FailureMessage::ICloudAuth)
    );

    // IMAP then verifies: the settled SMTP row switches to the SMTP-only sentence.
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, Ok(())),
    );
    let current = session(&state);
    assert_eq!(current.imap, ProtocolState::Verified);
    assert_eq!(current.phase, ConnectionPhase::Failed);
    assert_eq!(
        current
            .failures
            .for_protocol(SetupProtocol::Smtp)
            .map(|failure| failure.message.clone()),
        Some(FailureMessage::SmtpOnlyAuth)
    );
    assert_eq!(
        copy::failure_sentence(&FailureMessage::SmtpOnlyAuth),
        "IMAP worked, but SMTP rejected the password."
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_protocol_tasks_probe_each_mock_once() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-drive-probes").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let launched = press(&mut state);
    let messages = drive_all_tasks(launched).await;
    assert_eq!(imap.calls(), 1, "IMAP is probed exactly once");
    assert_eq!(smtp.calls(), 1, "SMTP is probed exactly once");
    assert_eq!(messages.len(), 2, "one outcome per protocol");
    for message in messages {
        apply(&mut state, message);
    }
    assert_eq!(session(&state).phase, ConnectionPhase::Ready);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_retry_only_failed_protocol() {
    let (root, imap, smtp, core, mut state, _creds) = first_run("onb-retry").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    to_connection(&mut state, Err(auth_error("imap.mail.me.com")), Ok(()));
    let first_attempt = session(&state).connection_attempt_id;

    let retry = press(&mut state);
    assert!(retry.units() > 0, "Retry launches only the failed protocol");
    let current = session(&state);
    assert_eq!(current.connection_attempt_id, first_attempt + 1);
    assert_eq!(current.imap, ProtocolState::Checking);
    assert_eq!(
        current.smtp,
        ProtocolState::Verified,
        "a verified row is never reset by a retry"
    );
    assert_eq!(current.phase, ConnectionPhase::Testing);

    // A stale completion from the previous attempt mutates nothing.
    apply(
        &mut state,
        Message::OnboardingProtocolTested(first_attempt, SetupProtocol::Imap, Ok(())),
    );
    assert_eq!(session(&state).imap, ProtocolState::Checking);

    let retry_messages = drive_all_tasks(retry).await;
    assert_eq!(imap.calls(), 1, "only the failed protocol is retested");
    assert_eq!(smtp.calls(), 0, "a verified row is not retested");
    assert_eq!(retry_messages.len(), 1);
    for message in retry_messages {
        apply(&mut state, message);
    }
    assert_eq!(session(&state).phase, ConnectionPhase::Ready);
    assert_eq!(session(&state).primary_label(), "Continue");

    // Both failed: Retry retests both.
    let (root2, _i2, _s2, core2, mut state2, _creds2) = first_run("onb-retry-both").await;
    to_provider(&mut state2);
    to_email(&mut state2);
    fill_email(&mut state2, "alice@icloud.com", "secret-pass");
    to_connection(
        &mut state2,
        Err(auth_error("imap.mail.me.com")),
        Err(auth_error("smtp.mail.me.com")),
    );
    assert_eq!(session(&state2).failed_protocols().len(), 2);
    let _ = press(&mut state2);
    assert_eq!(session(&state2).imap, ProtocolState::Checking);
    assert_eq!(session(&state2).smtp, ProtocolState::Checking);
    shutdown(root, core).await;
    shutdown(root2, core2).await;
}

#[tokio::test]
async fn onboarding_stale_attempt_results_are_discarded() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-stale").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let _ = press(&mut state);
    let attempt = session(&state).connection_attempt_id;

    // Back to Email invalidates the in-flight attempt.
    apply(&mut state, Message::OnboardingBack);
    assert_eq!(session(&state).step, Step::Email);
    assert!(session(&state).prepared_request.is_none());
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, Ok(())),
    );
    assert_eq!(session(&state).imap, ProtocolState::Checking);
    assert_eq!(session(&state).step, Step::Email);

    // Re-entry starts a newer attempt; the old one is still discarded.
    let _ = press(&mut state);
    let new_attempt = session(&state).connection_attempt_id;
    assert!(new_attempt > attempt);
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Smtp,
            Err(auth_error("smtp.mail.me.com")),
        ),
    );
    assert_eq!(session(&state).smtp, ProtocolState::Checking);

    // A save completion for an older attempt never enters Done.
    apply(
        &mut state,
        Message::OnboardingProtocolTested(new_attempt, SetupProtocol::Imap, Ok(())),
    );
    apply(
        &mut state,
        Message::OnboardingProtocolTested(new_attempt, SetupProtocol::Smtp, Ok(())),
    );
    let saved_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(saved_attempt, Ok(dummy_account())),
    );
    assert_eq!(session(&state).step, Step::Connection);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_saving_disables_navigation_and_saves_once() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-saving").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);

    let first = press(&mut state);
    assert_eq!(first.units(), 1, "exactly one add_account task");
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);
    assert_eq!(session(&state).primary_label(), "Saving");
    assert!(!session(&state).primary_enabled());
    assert!(!session(&state).back_available());
    assert!(
        state.onboarding_focus_stops().is_empty(),
        "Back, row help, and the primary leave the tab order while Saving"
    );

    // Double activation sends no second save.
    let second = press(&mut state);
    assert_eq!(second.units(), 0);

    // Back and Esc do nothing while Saving.
    let back = state.update(Message::OnboardingBack);
    assert_eq!(back.units(), 0);
    assert_eq!(session(&state).step, Step::Connection);
    let esc = state.update(Message::SurfaceEscape);
    assert_eq!(esc.units(), 0);
    assert_eq!(session(&state).step, Step::Connection);

    // Deep links are refused while the save is in flight.
    let deep_link = state.update(Message::OpenThread {
        account_id: dummy_account().account_id,
        thread_id: mail_core::domain::ThreadId::new_v7(),
    });
    assert_eq!(deep_link.units(), 0);
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);

    // Only the matching completion enters Done.
    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(save_attempt - 1, Ok(dummy_account())),
    );
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_save_snapshot_refresh_does_not_navigate() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-save-refresh").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let _ = press(&mut state);
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);

    // A refresh that predates the commit must not navigate or show Done.
    let snapshot_seq = state.snapshot_seq;
    let empty = AppSnapshot {
        settings: state.snapshot.settings.clone(),
        accounts: Vec::new(),
        outbox_items: Vec::new(),
    };
    apply(&mut state, Message::SnapshotLoaded(snapshot_seq, Ok(empty)));
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(session(&state).step, Step::Connection);
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_save_success_enters_done() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-save-ok").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let mut saved = dummy_account();
    saved.smtp_username = String::from("alice@icloud.com");
    saved.initial_sync_completed = false;
    let saved_id = saved.account_id.clone();
    save_to_done(&mut state, saved);

    let current = session(&state);
    assert_eq!(current.step_index(), 5);
    assert_eq!(current.primary_label(), "Inbox");
    assert!(!current.back_available());
    assert_eq!(current.saved_account, Some(saved_id.clone()));
    assert!(
        state
            .snapshot
            .accounts
            .iter()
            .any(|account| account.account_id == saved_id)
    );
    assert_eq!(focus(&state), Some(OnboardingFocus::Primary));
    assert!(state.snapshot.settings.default_account_id.is_some());
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_save_failure_stays_on_connection() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-save-fail").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let _ = press(&mut state);
    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(
            save_attempt,
            Err(CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            }),
        ),
    );

    let current = session(&state);
    assert_eq!(current.step, Step::Connection);
    assert_eq!(current.phase, ConnectionPhase::SaveFailed);
    assert_eq!(current.imap, ProtocolState::Verified);
    assert_eq!(current.smtp, ProtocolState::Verified);
    assert_eq!(current.primary_label(), "Retry");
    assert!(current.back_available());
    let save = current.save_failure.as_ref().expect("save failure");
    assert_eq!(save.layer, SaveLayer::Credentials);
    assert!(save.rows_to_fail.is_empty());
    assert!(
        current
            .live_message()
            .expect("announcement")
            .contains("Windows Credential Manager")
    );

    // Retry save reruns only the save.
    let retry = press(&mut state);
    assert_eq!(retry.units(), 1);
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_save_reverify_failure_marks_rows() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-save-reverify").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let _ = press(&mut state);
    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(save_attempt, Err(auth_error("imap.mail.me.com"))),
    );
    let current = session(&state);
    assert_eq!(current.phase, ConnectionPhase::Failed);
    assert_eq!(current.imap, ProtocolState::Failed(SetupCause::Password));
    assert_eq!(current.smtp, ProtocolState::Verified);
    assert!(current.save_failure.is_none());
    assert_eq!(current.failed_protocols(), vec![SetupProtocol::Imap]);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_no_auto_retry_or_redirect() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-no-auto").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    to_connection(&mut state, Err(auth_error("imap.mail.me.com")), Ok(()));
    let phase = session(&state).phase;
    let imap_state = session(&state).imap;

    // No timer or clock: a rendered idle frame changes nothing.
    let _ = state.view();
    assert_eq!(session(&state).phase, phase);
    assert_eq!(session(&state).imap, imap_state);
    assert_eq!(session(&state).step, Step::Connection);

    // Done never redirects by itself.
    if let Some(session) = state.onboarding.as_mut() {
        session.step = Step::Done;
        session.saved_account = Some(dummy_account().account_id);
    }
    let _ = state.view();
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(session(&state).step, Step::Done);
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Failure copy and edit routes
// ---------------------------------------------------------------------------

fn custom_request() -> mail_core::domain::AddAccountRequest {
    mail_core::domain::AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from("Custom"),
        from_email: String::from("alice@custom.example"),
        imap_host: String::from("imap.custom.example"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("alice@custom.example"),
        imap_password: SecretString::new("secret-pass"),
        smtp_host: String::from("smtp.custom.example"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("alice@custom.example"),
        smtp_password: SecretString::new("secret-pass"),
    }
}

#[tokio::test]
async fn onboarding_failure_copy_has_no_raw_errors() {
    let request = custom_request();
    let errors = vec![
        auth_error("imap.custom.example"),
        CoreError::TlsError {
            host: String::from("imap.custom.example"),
            port: 993,
            reason: "tls_handshake_failed",
        },
        CoreError::ConnectionFailed {
            host: String::from("smtp.custom.example"),
            port: 587,
            reason: "tcp_connect_failed",
        },
        CoreError::ConnectionFailed {
            host: String::from("smtp.custom.example"),
            port: 587,
            reason: "timeout",
        },
    ];
    for error in errors {
        let view = classify_test_failure(
            &error,
            SetupProtocol::Smtp,
            &request,
            false,
            PasswordSource::Primary,
        );
        let sentence = crate::app::onboarding::copy::failure_sentence(&view.message);
        assert!(
            !sentence.contains(":587"),
            "no host:port in copy: {sentence}"
        );
        assert!(
            !sentence.contains(":993"),
            "no host:port in copy: {sentence}"
        );
        for forbidden in [
            "AuthRejected",
            "TlsError",
            "ConnectionFailed",
            "ImplicitTls",
            "RequiredStartTls",
            "CoreError",
            "Validation(",
        ] {
            assert!(
                !sentence.contains(forbidden),
                "{forbidden} leaked: {sentence}"
            );
        }
        assert!(!sentence.contains("secret-pass"));
        assert_eq!(view.host.as_deref(), Some("smtp.custom.example"));
    }

    // Save-layer failures map to the two layer sentences.
    let cred = classify_save_failure(
        &CoreError::Credentials {
            op: "cred_set",
            reason: "injected_write_failure",
        },
        &request,
        PasswordSource::Primary,
        PasswordSource::Primary,
    );
    match cred {
        SaveFailure::Layer(view) => {
            assert_eq!(view.layer, SaveLayer::Credentials);
            assert_eq!(
                view.primary,
                crate::app::onboarding::FailurePrimary::RetrySave
            );
        }
        other => panic!("expected layer failure: {other:?}"),
    }
    let device = classify_save_failure(
        &CoreError::Storage {
            op: "insert_account",
            kind: mail_core::error::StorageErrorKind::DiskFull,
        },
        &request,
        PasswordSource::Primary,
        PasswordSource::Primary,
    );
    assert!(matches!(
        device,
        SaveFailure::Layer(ref view) if view.layer == SaveLayer::Device
    ));

    // Host matching: exactly one protocol fails, both or neither fails both.
    let one = classify_save_failure(
        &auth_error("imap.custom.example"),
        &request,
        PasswordSource::Primary,
        PasswordSource::Primary,
    );
    assert!(
        matches!(one, SaveFailure::Reverify { ref rows, .. } if rows == &vec![SetupProtocol::Imap])
    );
    let both = classify_save_failure(
        &auth_error("imap.custom.example"),
        &request,
        PasswordSource::Primary,
        PasswordSource::Primary,
    );
    assert!(matches!(both, SaveFailure::Reverify { .. }));
    let ambiguous = classify_save_failure(
        &auth_error("unknown.example"),
        &request,
        PasswordSource::Primary,
        PasswordSource::Primary,
    );
    match ambiguous {
        SaveFailure::Reverify { rows, views } => {
            assert_eq!(rows.len(), 2);
            assert!(views.iter().all(|view| view.action.edit.is_none()));
        }
        other => panic!("expected reverify failure: {other:?}"),
    }
}

#[tokio::test]
async fn onboarding_unexpected_probe_error_maps_to_server() {
    let request = custom_request();
    let view = classify_test_failure(
        &CoreError::Runtime {
            op: "probe",
            reason: "panicked",
        },
        SetupProtocol::Imap,
        &request,
        false,
        PasswordSource::Primary,
    );
    assert_eq!(view.cause, SetupCause::Server);
    assert_eq!(view.stage, crate::app::onboarding::SetupStage::Imap);
    assert_eq!(view.modal, ModalKind::Error);
    assert_eq!(view.action.primary, FailurePrimary::Retry);
    assert_eq!(view.host.as_deref(), Some("imap.custom.example"));
    assert_eq!(
        view.message,
        FailureMessage::Unreachable {
            host: String::from("imap.custom.example")
        }
    );
    let sentence = copy::failure_sentence(&view.message);
    assert!(!sentence.contains(":993"));
    assert!(!sentence.contains("Runtime"));
}

#[tokio::test]
async fn onboarding_edit_details_routes_by_cause() {
    // Custom TLS failure routes to the Advanced TLS field.
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-edit-tls").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.custom.example", "smtp.custom.example");
    to_email(&mut state);
    fill_email(&mut state, "alice@custom.example", "secret-pass");
    to_connection(
        &mut state,
        Err(CoreError::TlsError {
            host: String::from("imap.custom.example"),
            port: 993,
            reason: "tls_handshake_failed",
        }),
        Ok(()),
    );
    let failure = session(&state).failures.first().cloned().expect("failure");
    assert_eq!(failure.cause, SetupCause::Tls);
    assert_eq!(failure.action.edit, Some(SetupField::ImapTls));
    apply(&mut state, Message::OnboardingEditDetails);
    let current = session(&state);
    assert_eq!(current.step, Step::Provider);
    assert!(current.custom.advanced_open);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::ImapTls(TlsMode::ImplicitTls))
    );
    assert!(
        current.field_errors.get(SetupField::ImapTls).is_some(),
        "the TLS field is marked danger"
    );
    apply(
        &mut state,
        Message::OnboardingCustomTlsSelected(SetupProtocol::Imap, TlsMode::RequiredStartTls),
    );
    assert!(
        session(&state)
            .field_errors
            .get(SetupField::ImapTls)
            .is_none(),
        "selecting a TLS mode clears the danger state"
    );
    shutdown(root, core).await;

    // Preset TLS failure has no Edit details at all.
    let (root2, _i2, _s2, core2, mut state2, _creds2) = first_run("onb-edit-preset").await;
    to_provider(&mut state2);
    to_email(&mut state2);
    fill_email(&mut state2, "alice@icloud.com", "secret-pass");
    to_connection(
        &mut state2,
        Err(CoreError::TlsError {
            host: String::from("imap.mail.me.com"),
            port: 993,
            reason: "tls_handshake_failed",
        }),
        Ok(()),
    );
    let failure = session(&state2).failures.first().cloned().expect("failure");
    assert_eq!(failure.action.edit, None);
    let stops = state2.onboarding_focus_stops();
    assert!(
        !stops
            .iter()
            .any(|stop| stop.target == SurfaceFocus::Onboarding(OnboardingFocus::EditDetails))
    );
    shutdown(root2, core2).await;
}

#[tokio::test]
async fn onboarding_auth_edit_details_routes_to_password_source() {
    // Primary fallback: the fix lives on step 3.
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-edit-primary").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    to_connection(&mut state, Err(auth_error("imap.mail.me.com")), Ok(()));
    apply(&mut state, Message::OnboardingEditDetails);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(focus(&state), Some(OnboardingFocus::Password));
    assert!(
        session(&state)
            .field_errors
            .get(SetupField::Password)
            .is_some()
    );
    shutdown(root, core).await;

    // Advanced override: the fix lives on the Custom Advanced password field.
    let (root2, _i2, _s2, core2, mut state2, _creds2) = first_run("onb-edit-override").await;
    to_provider(&mut state2);
    apply(
        &mut state2,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state2, "imap.custom.example", "smtp.custom.example");
    apply(
        &mut state2,
        Message::OnboardingCustomPasswordChanged(
            SetupProtocol::Imap,
            SecretString::new(String::from("imap-secret")),
        ),
    );
    to_email(&mut state2);
    fill_email(&mut state2, "alice@custom.example", "primary-secret");
    to_connection(&mut state2, Err(auth_error("imap.custom.example")), Ok(()));
    apply(&mut state2, Message::OnboardingEditDetails);
    let current = session(&state2);
    assert_eq!(current.step, Step::Provider);
    assert_eq!(current.provider_view, ProviderView::CustomServers);
    assert!(current.custom.advanced_open);
    assert_eq!(focus(&state2), Some(OnboardingFocus::ImapPassword));
    assert!(current.field_errors.get(SetupField::ImapPassword).is_some());
    shutdown(root2, core2).await;
}

// ---------------------------------------------------------------------------
// Help modal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_help_modal_modes() {
    use crate::app::onboarding::copy;
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-help-modes").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::ProviderHelp),
    );
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Provider)
    );
    let (title, _intro, rows) = copy::provider_help();
    assert_eq!(title, "Which provider?");
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| !row.hint.is_empty()));
    for (row, provider) in rows.iter().zip([
        ProviderKind::ICloud,
        ProviderKind::Fastmail,
        ProviderKind::Gmail,
        ProviderKind::Custom,
    ]) {
        assert_eq!(row.name, copy::provider_label(provider));
        assert_eq!(
            row.hint,
            copy::provider_hint(provider),
            "the modal and tile hint share one source"
        );
    }
    apply(&mut state, Message::OnboardingCloseHelp);

    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::PasswordHelp),
    );
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Password(ProviderKind::ICloud))
    );
    assert_eq!(
        copy::password_help(ProviderKind::ICloud).title,
        "Get an app-specific password from Apple"
    );
    assert!(copy::password_help(ProviderKind::ICloud).link.is_some());
    assert!(copy::password_help(ProviderKind::Fastmail).link.is_none());
    assert!(
        copy::password_help(ProviderKind::Custom)
            .note
            .contains("OAuth")
    );
    apply(&mut state, Message::OnboardingCloseHelp);

    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    to_connection(&mut state, Err(auth_error("imap.mail.me.com")), Ok(()));
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::RowHelp(SetupProtocol::Imap)),
    );
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Password(ProviderKind::ICloud))
    );
    apply(&mut state, Message::OnboardingCloseHelp);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::RowHelp(SetupProtocol::Imap)),
        "modal close returns to the exact trigger"
    );

    // Save failure help names the layer.
    if let Some(session) = state.onboarding.as_mut() {
        session.phase = ConnectionPhase::SaveFailed;
        session.save_failure = Some(crate::app::onboarding::SaveFailureView {
            layer: SaveLayer::Device,
            rows_to_fail: Vec::new(),
            message: FailureMessage::DeviceSave,
            primary: crate::app::onboarding::FailurePrimary::RetrySave,
        });
    }
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::SaveHelp),
    );
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Save(SaveLayer::Device))
    );
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_help_modal_focus_and_copy() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-help-copy").await;
    to_provider(&mut state);
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::PasswordHelp),
    );
    assert_eq!(focus(&state), Some(OnboardingFocus::HelpClose));
    assert_eq!(
        state
            .onboarding_focus_stops()
            .iter()
            .map(|stop| stop.target.clone())
            .collect::<Vec<_>>(),
        vec![
            SurfaceFocus::Onboarding(OnboardingFocus::HelpClose),
            SurfaceFocus::Onboarding(OnboardingFocus::HelpCopy),
            SurfaceFocus::Onboarding(OnboardingFocus::HelpLink),
            SurfaceFocus::Onboarding(OnboardingFocus::HelpDone),
        ],
        "Tab stays inside the modal"
    );

    // Empty email disables Copy email.
    let copy_task = state.update(Message::OnboardingCopyEmail);
    assert_eq!(copy_task.units(), 0);
    assert_eq!(session(&state).copy_state, CopyState::Idle);
    assert_eq!(
        crate::app::onboarding::copy::COPY_EMAIL_EMPTY,
        "Enter your email first"
    );

    // External links open only the matching variant's exact allowlisted URL.
    apply(
        &mut state,
        Message::OnboardingOpenExternalLink(HelpLink::AppleId),
    );
    assert_eq!(
        state.opened_external_urls,
        vec![String::from("https://appleid.apple.com/account/manage")]
    );
    state.opened_external_urls.clear();
    apply(&mut state, Message::OnboardingCloseHelp);
    to_email(&mut state);
    fill_email(&mut state, "alice@example.com", "secret-pass");
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::PasswordHelp),
    );
    apply(
        &mut state,
        Message::OnboardingOpenExternalLink(HelpLink::GoogleAppPasswords),
    );
    assert!(
        state.opened_external_urls.is_empty(),
        "the wrong variant link is refused"
    );
    apply(
        &mut state,
        Message::OnboardingOpenExternalLink(HelpLink::AppleId),
    );
    assert_eq!(
        state.opened_external_urls,
        vec![String::from("https://appleid.apple.com/account/manage")]
    );

    // Copy flips to Copied for two seconds, then resets.
    let copy_task = state.update(Message::OnboardingCopyEmail);
    assert!(copy_task.units() > 0, "Copy email writes the clipboard");
    assert_eq!(session(&state).copy_state, CopyState::Copied);
    apply(&mut state, Message::OnboardingCopiedTimeout);
    assert_eq!(session(&state).copy_state, CopyState::Idle);

    // Esc closes the modal first and returns focus to the trigger.
    let esc = state.update(Message::SurfaceEscape);
    assert_eq!(esc.units(), 1, "closing the modal restores trigger focus");
    assert!(session(&state).help.is_none());
    assert_eq!(focus(&state), Some(OnboardingFocus::PasswordHelp));
    assert_eq!(
        session(&state).step,
        Step::Email,
        "the modal never advances"
    );
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Copy budget, accessibility, focus
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_copy_allowlist_and_zero_sentences() {
    use crate::app::onboarding::copy::{FORBIDDEN_VISIBLE, VISIBLE_ALLOWLIST};

    fn is_user_data_or_numerals(entry: &str) -> bool {
        entry.chars().all(|c| c.is_ascii_digit() || c == '/') || entry.contains('@')
    }

    fn assert_state_copy(state: &AppState) {
        let visible = session(state).visible_strings();
        assert!(!visible.is_empty(), "every step paints something");
        for entry in &visible {
            assert!(
                VISIBLE_ALLOWLIST.contains(&entry.as_str()) || is_user_data_or_numerals(entry),
                "unapproved visible string {entry:?} on {:?}",
                session(state).step
            );
            for forbidden in FORBIDDEN_VISIBLE {
                assert!(
                    !entry.contains(forbidden),
                    "forbidden visible string {forbidden:?} in {entry:?}"
                );
            }
            for raw in [
                "host:port",
                "AuthRejected",
                "CoreError",
                "ImplicitTls",
                "RequiredStartTls",
            ] {
                assert!(
                    !entry.contains(raw),
                    "{raw} leaked into visible copy: {entry:?}"
                );
            }
            assert!(!entry.contains('—'), "em dash in visible copy");
            if !is_user_data_or_numerals(entry) {
                assert!(
                    !entry.ends_with('.') && !entry.ends_with('?') && !entry.ends_with('!'),
                    "visible string is a sentence: {entry}"
                );
            }
        }
    }

    // The approved set itself carries no sentence punctuation, em dash, or raw error.
    for visible in VISIBLE_ALLOWLIST {
        assert!(
            !visible.ends_with('.') && !visible.ends_with('?') && !visible.ends_with('!'),
            "visible string is a sentence: {visible}"
        );
        assert!(!visible.contains('—'), "em dash in visible copy");
    }
    // The happy-path multi-word strings are the approved set.
    let multi_word: Vec<&&str> = VISIBLE_ALLOWLIST
        .iter()
        .filter(|text| text.split_whitespace().count() > 1)
        .collect();
    for required in [
        "Set up your mail",
        "App-specific password",
        "App password",
        "Welcome to M41L",
    ] {
        assert!(
            multi_word.iter().any(|text| **text == required),
            "missing approved string: {required}"
        );
    }
    assert!(
        multi_word.len() <= 8,
        "unexpected prose on the five screens: {multi_word:?}"
    );

    // Modal prose also carries no em dash or raw error/port strings.
    let mut prose = vec![
        copy::WELCOME_DESCRIPTION,
        copy::DONE_DESCRIPTION,
        copy::SECURITY_LINE,
        copy::SAVE_NOT_SAVED,
    ];
    for provider in [
        ProviderKind::ICloud,
        ProviderKind::Fastmail,
        ProviderKind::Gmail,
        ProviderKind::Custom,
    ] {
        let help = copy::password_help(provider);
        prose.extend([help.title, help.intro, help.note, help.security]);
        prose.extend(help.steps);
        prose.push(copy::auth_first_line(provider));
    }
    let (title, intro, rows) = copy::provider_help();
    prose.extend([title, intro]);
    prose.extend(rows.iter().map(|row| row.hint));
    for text in prose {
        assert!(!text.contains('—'), "em dash in modal copy: {text}");
        for raw in [
            "host:port",
            "AuthRejected",
            "CoreError",
            "ImplicitTls",
            "RequiredStartTls",
        ] {
            assert!(!text.contains(raw), "{raw} in modal copy: {text}");
        }
    }

    // Walk every step and error state and audit what the session would paint.
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-copy-budget").await;
    assert_state_copy(&state); // Welcome

    to_provider(&mut state);
    assert_state_copy(&state); // Provider tiles
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    assert_state_copy(&state); // Custom sub-state
    apply(&mut state, Message::OnboardingToggleAdvanced);
    assert_state_copy(&state); // Custom Advanced

    apply(&mut state, Message::OnboardingShowProviderTiles);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::ICloud),
    );
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingEmailChanged(String::from("alice@gmail.com")),
    );
    apply(&mut state, Message::SurfaceFocusMove(1));
    assert_state_copy(&state); // Email with the advisory chip

    fill_email(&mut state, "alice@gmail.com", "secret-pass");
    let _ = press(&mut state);
    assert_state_copy(&state); // Connection, Checking

    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Imap,
            Err(auth_error("imap.mail.me.com")),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    assert_state_copy(&state); // Connection, Failed with a cause and Edit details

    let _ = press(&mut state);
    let retry_attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(retry_attempt, SetupProtocol::Imap, Ok(())),
    );
    assert_state_copy(&state); // Connection, Ready

    let _ = press(&mut state);
    assert_state_copy(&state); // Saving

    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(
            save_attempt,
            Err(CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            }),
        ),
    );
    assert_state_copy(&state); // SaveFailed with the Save alert

    let _ = press(&mut state);
    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(save_attempt, Ok(dummy_account())),
    );
    assert_state_copy(&state); // Done
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_progress_accessibility() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-a11y-progress").await;
    let progress = session(&state).progress();
    assert_eq!(progress.group_label, "Setup progress");
    assert_eq!(progress.value_text, "Step 1 of 5, Welcome");
    assert!(!progress.focusable);
    assert_eq!(progress.min, 1);
    assert_eq!(progress.max, 5);
    to_provider(&mut state);
    assert_eq!(
        session(&state).progress().value_text,
        "Step 2 of 5, Provider"
    );
    assert_eq!(
        session(&state).announcement.as_deref(),
        Some("Step 2 of 5, Provider"),
        "one polite announcement per step change"
    );
    assert_eq!(
        session(&state).live_message().as_deref(),
        Some("Step 2 of 5, Provider")
    );
    if let Some(session) = state.onboarding.as_mut() {
        session.step = Step::Done;
        session.announcement = Some(session.progress().value_text.clone());
    }
    assert_eq!(session(&state).progress().value_text, "Step 5 of 5, Done");
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_protocol_eye_names_follow_visibility() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-eye-names").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    to_email(&mut state);
    assert_eq!(
        session(&state).protocol_eye_name(SetupProtocol::Imap),
        copy::SHOW_IMAP_PASSWORD
    );
    assert_eq!(
        session(&state).protocol_eye_name(SetupProtocol::Smtp),
        copy::SHOW_SMTP_PASSWORD
    );
    apply(
        &mut state,
        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Imap),
    );
    assert_eq!(
        session(&state).protocol_eye_name(SetupProtocol::Imap),
        copy::HIDE_IMAP_PASSWORD
    );
    apply(
        &mut state,
        Message::OnboardingToggleProtocolPasswordVisibility(SetupProtocol::Smtp),
    );
    assert_eq!(
        session(&state).protocol_eye_name(SetupProtocol::Smtp),
        copy::HIDE_SMTP_PASSWORD
    );
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_label_in_name_and_live_status() {
    use crate::app::onboarding::copy;
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-a11y-label").await;
    to_provider(&mut state);
    to_email(&mut state);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::Email),
        "Email step lands on Email"
    );
    assert_eq!(session(&state).email_example(), "name@icloud.com");
    assert_eq!(copy::IMAP_HOST, "IMAP host");
    assert!(copy::IMAP_HOST.contains("IMAP"));
    assert!(copy::SMTP_HOST.contains("SMTP"));
    assert_eq!(copy::IMAP_PASSWORD, "IMAP password");
    assert_eq!(copy::SMTP_PASSWORD, "SMTP password");
    assert!(
        copy::IMAP_PASSWORD
            .to_ascii_lowercase()
            .contains("password")
    );
    assert!(
        copy::SMTP_PASSWORD
            .to_ascii_lowercase()
            .contains("password")
    );
    assert_eq!(copy::SHOW_IMAP_PASSWORD, "Show IMAP password");
    assert_eq!(copy::HIDE_SMTP_PASSWORD, "Hide SMTP password");

    // The view renders these same names; a swap cannot pass this test while shipping.
    let names = crate::app::onboarding::control_names();
    assert_eq!(names.back, copy::BACK);
    assert_eq!(names.provider_help, copy::WHICH_PROVIDER);
    assert_eq!(names.back_to_providers, copy::BACK_TO_PROVIDERS);
    assert_eq!(names.advanced, copy::ADVANCED_TOGGLE_NAME);
    assert_eq!(names.save_help, copy::SAVE_HELP);
    assert_eq!(names.close, copy::CLOSE);
    assert_eq!(session(&state).primary_eye_name(), copy::SHOW_PASSWORD);
    apply(&mut state, Message::OnboardingTogglePasswordVisibility);
    assert_eq!(session(&state).primary_eye_name(), copy::HIDE_PASSWORD);
    assert_eq!(session(&state).imap_host_placeholder(), copy::IMAP);
    assert_eq!(session(&state).smtp_host_placeholder(), copy::SMTP);

    // Both verified rows carry the save description on the primary.
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let current = session(&state);
    assert_eq!(
        current.row_group_label(SetupProtocol::Imap),
        "IMAP connection, verified"
    );
    assert_eq!(
        current.row_group_label(SetupProtocol::Smtp),
        "SMTP connection, verified"
    );
    assert_eq!(current.primary_description(), Some(copy::SAVE_DESCRIPTION));
    shutdown(root, core).await;

    // A real failed row exists when its help name is asserted, and it does not steal focus.
    let (root2, _i2, _s2, core2, mut state2, _creds2) = first_run("onb-a11y-failed-row").await;
    to_provider(&mut state2);
    to_email(&mut state2);
    fill_email(&mut state2, "alice@icloud.com", "secret-pass");
    let launched = press(&mut state2);
    assert!(launched.units() > 0);
    let before = focus(&state2);
    let attempt = session(&state2).connection_attempt_id;
    apply(
        &mut state2,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Imap,
            Err(auth_error("imap.mail.me.com")),
        ),
    );
    assert_eq!(focus(&state2), before);
    let failed = session(&state2);
    assert_eq!(
        failed.row_group_label(SetupProtocol::Imap),
        "IMAP connection, failed, Password"
    );
    assert_eq!(
        failed.row_help_name(SetupProtocol::Imap),
        "Which password do I use?"
    );
    apply(
        &mut state2,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    assert_eq!(session(&state2).phase, ConnectionPhase::Failed);
    shutdown(root2, core2).await;
}

#[tokio::test]
async fn onboarding_focus_targets_and_returns() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-focus").await;
    assert_eq!(focus(&state), Some(OnboardingFocus::Primary));
    to_provider(&mut state);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::ProviderTile(ProviderKind::ICloud))
    );
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    assert_eq!(focus(&state), Some(OnboardingFocus::ImapHost));
    apply(&mut state, Message::OnboardingShowProviderTiles);
    assert_eq!(
        focus(&state),
        Some(OnboardingFocus::ProviderTile(ProviderKind::Custom))
    );
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    to_email(&mut state);
    assert_eq!(focus(&state), Some(OnboardingFocus::Email));

    // Esc is Back on Email.
    apply(&mut state, Message::SurfaceEscape);
    assert_eq!(session(&state).step, Step::Provider);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_enter_activates_primary_from_text_and_status_stops() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-enter").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");

    // Enter on the Email text stop is Continue, not a no-op.
    state.surface_focus = Some(SurfaceFocus::Onboarding(OnboardingFocus::Email));
    let launched = state.update(Message::SurfaceActivateFocus);
    assert!(launched.units() > 0, "Enter presses Continue");
    assert_eq!(session(&state).step, Step::Connection);

    // Enter on the Ready status region is Continue too.
    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, Ok(())),
    );
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    assert_eq!(session(&state).phase, ConnectionPhase::Ready);
    state.surface_focus = Some(SurfaceFocus::Onboarding(OnboardingFocus::StatusRegion));
    let saving = state.update(Message::SurfaceActivateFocus);
    assert_eq!(
        saving.units(),
        1,
        "Enter presses the primary from the status region"
    );
    assert_eq!(session(&state).phase, ConnectionPhase::Saving);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_custom_advanced_tab_order() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-tab-order").await;
    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    apply(&mut state, Message::OnboardingToggleAdvanced);
    let stops: Vec<OnboardingFocus> = state
        .onboarding_focus_stops()
        .iter()
        .map(|stop| match &stop.target {
            SurfaceFocus::Onboarding(target) => target.clone(),
            other => panic!("unexpected surface stop {other:?}"),
        })
        .collect();
    assert_eq!(
        stops,
        vec![
            OnboardingFocus::Back,
            OnboardingFocus::ProviderHelp,
            OnboardingFocus::ShowTiles,
            OnboardingFocus::AdvancedToggle,
            OnboardingFocus::ImapHost,
            OnboardingFocus::SmtpHost,
            OnboardingFocus::ImapPort,
            OnboardingFocus::SmtpPort,
            OnboardingFocus::ImapTls(TlsMode::ImplicitTls),
            OnboardingFocus::ImapTls(TlsMode::RequiredStartTls),
            OnboardingFocus::SmtpTls(TlsMode::ImplicitTls),
            OnboardingFocus::SmtpTls(TlsMode::RequiredStartTls),
            OnboardingFocus::ImapUsername,
            OnboardingFocus::SmtpUsername,
            OnboardingFocus::ImapPassword,
            OnboardingFocus::ImapEye,
            OnboardingFocus::SmtpPassword,
            OnboardingFocus::SmtpEye,
            OnboardingFocus::Primary,
        ]
    );
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_stop_activation_messages_are_driven() {
    fn activate(state: &mut AppState, target: OnboardingFocus) {
        state.surface_focus = Some(SurfaceFocus::Onboarding(target));
        let _ = state.update(Message::SurfaceActivateFocus);
    }

    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-activate").await;

    // Welcome primary, then Back from Provider.
    activate(&mut state, OnboardingFocus::Primary);
    assert_eq!(session(&state).step, Step::Provider);
    activate(&mut state, OnboardingFocus::Back);
    assert_eq!(session(&state).step, Step::Welcome);
    let _ = press(&mut state);

    // Provider help opens and closes, returning focus to its trigger.
    activate(&mut state, OnboardingFocus::ProviderHelp);
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Provider)
    );
    activate(&mut state, OnboardingFocus::HelpClose);
    assert!(session(&state).help.is_none());
    assert_eq!(focus(&state), Some(OnboardingFocus::ProviderHelp));

    // Tile selection, the Custom server sub-state, and the Advanced disclosure.
    activate(
        &mut state,
        OnboardingFocus::ProviderTile(ProviderKind::Custom),
    );
    assert_eq!(session(&state).provider, ProviderKind::Custom);
    let _ = press(&mut state);
    assert_eq!(session(&state).provider_view, ProviderView::CustomServers);
    activate(&mut state, OnboardingFocus::AdvancedToggle);
    assert!(session(&state).custom.advanced_open);
    activate(&mut state, OnboardingFocus::ShowTiles);
    assert_eq!(session(&state).provider_view, ProviderView::Tiles);
    custom_hosts(&mut state, "imap.example.com", "smtp.example.com");
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Email);

    // The step-3 eye toggles visibility and returns focus to the password field.
    activate(&mut state, OnboardingFocus::PasswordEye);
    assert!(session(&state).password_visible);
    assert_eq!(focus(&state), Some(OnboardingFocus::Password));

    // Password help opens; Copy flips to Copied; Done closes and restores focus.
    fill_email(&mut state, "alice@example.com", "secret-pass");
    activate(&mut state, OnboardingFocus::PasswordHelp);
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Password(ProviderKind::Custom))
    );
    activate(&mut state, OnboardingFocus::HelpCopy);
    assert_eq!(session(&state).copy_state, CopyState::Copied);
    activate(&mut state, OnboardingFocus::HelpDone);
    assert!(session(&state).help.is_none());
    assert_eq!(focus(&state), Some(OnboardingFocus::PasswordHelp));

    // Continue launches both probes; a failed IMAP row exposes its help and Edit details.
    let launched = press(&mut state);
    assert!(launched.units() > 0);
    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Imap,
            Err(auth_error("imap.example.com")),
        ),
    );
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    activate(&mut state, OnboardingFocus::RowHelp(SetupProtocol::Imap));
    assert_eq!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Password(ProviderKind::Custom))
    );
    activate(&mut state, OnboardingFocus::HelpClose);
    activate(&mut state, OnboardingFocus::EditDetails);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(focus(&state), Some(OnboardingFocus::Password));

    // A save failure exposes Save help.
    let _ = press(&mut state);
    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, Ok(())),
    );
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    let _ = press(&mut state);
    let save_attempt = session(&state).save_attempt_id;
    apply(
        &mut state,
        Message::OnboardingSaveCompleted(
            save_attempt,
            Err(CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            }),
        ),
    );
    assert_eq!(session(&state).phase, ConnectionPhase::SaveFailed);
    activate(&mut state, OnboardingFocus::SaveHelp);
    assert!(matches!(
        session(&state).help.as_ref().map(|help| help.mode.clone()),
        Some(HelpMode::Save(_))
    ));
    activate(&mut state, OnboardingFocus::HelpClose);

    // The Gmail password help link opens the allowlisted URL through the capture.
    apply(&mut state, Message::OnboardingBack);
    apply(&mut state, Message::OnboardingBack);
    // Back from Email restores the Custom server sub-state; the grid icon returns to tiles.
    activate(&mut state, OnboardingFocus::ShowTiles);
    activate(
        &mut state,
        OnboardingFocus::ProviderTile(ProviderKind::Gmail),
    );
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Email);
    fill_email(&mut state, "alice@gmail.com", "secret-pass");
    activate(&mut state, OnboardingFocus::PasswordHelp);
    activate(&mut state, OnboardingFocus::HelpLink);
    assert_eq!(
        state.opened_external_urls,
        vec![String::from("https://myaccount.google.com/apppasswords")]
    );
    activate(&mut state, OnboardingFocus::HelpDone);
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_help_overlay_renders_every_variant_at_640() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-help-render").await;
    apply(
        &mut state,
        Message::WindowResized(iced::Size::new(640.0, 480.0)),
    );

    to_provider(&mut state);
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::ProviderHelp),
    );
    let _ = state.view();
    // A modal left open cannot paint over another surface.
    state.surface = ActiveSurface::MessageView;
    let _ = state.view();
    state.surface = ActiveSurface::Onboarding;
    apply(&mut state, Message::OnboardingCloseHelp);

    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::PasswordHelp),
    );
    let _ = state.view();
    apply(&mut state, Message::OnboardingCloseHelp);

    // Error variant from a failed TLS row.
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    to_connection(
        &mut state,
        Err(CoreError::TlsError {
            host: String::from("imap.mail.me.com"),
            port: 993,
            reason: "tls_handshake_failed",
        }),
        Ok(()),
    );
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::RowHelp(SetupProtocol::Imap)),
    );
    assert!(matches!(
        session(&state).help.as_ref().map(|help| &help.mode),
        Some(HelpMode::Error(_))
    ));
    let _ = state.view();
    apply(&mut state, Message::OnboardingCloseHelp);

    // Save variant.
    if let Some(session) = state.onboarding.as_mut() {
        session.phase = ConnectionPhase::SaveFailed;
        session.save_failure = Some(crate::app::onboarding::SaveFailureView {
            layer: SaveLayer::Credentials,
            rows_to_fail: Vec::new(),
            message: FailureMessage::CredentialSave,
            primary: FailurePrimary::RetrySave,
        });
    }
    apply(
        &mut state,
        Message::OnboardingOpenHelp(HelpTrigger::SaveHelp),
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_reduced_motion_and_render() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-motion").await;
    apply(
        &mut state,
        Message::WindowResized(iced::Size::new(640.0, 480.0)),
    );
    assert!(!state.has_active_loading());

    let render = |state: &AppState| {
        let _ = state.view();
    };
    render(&state);
    to_provider(&mut state);
    render(&state);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::Custom),
    );
    render(&state);
    apply(&mut state, Message::OnboardingToggleAdvanced);
    render(&state);
    apply(&mut state, Message::OnboardingShowProviderTiles);
    apply(
        &mut state,
        Message::OnboardingProviderSelected(ProviderKind::ICloud),
    );
    to_email(&mut state);
    render(&state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let _ = press(&mut state);
    render(&state);
    let attempt = session(&state).connection_attempt_id;
    apply(
        &mut state,
        Message::OnboardingProtocolTested(
            attempt,
            SetupProtocol::Imap,
            Err(CoreError::TlsError {
                host: String::from("imap.mail.me.com"),
                port: 993,
                reason: "tls_handshake_failed",
            }),
        ),
    );
    render(&state);
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Smtp, Ok(())),
    );
    render(&state);
    apply(&mut state, Message::OnboardingEditDetails);
    render(&state);
    assert!(!state.has_active_loading());

    use iced_runtime::futures::subscription;
    let recipes = subscription::into_recipes(state.subscription()).len();
    assert_eq!(recipes, 5, "onboarding adds no animation tick subscription");
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Done and landing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_done_screen_and_landing_scope() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-landing").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    let mut saved = pending_sync_account();
    saved.smtp_username = String::from("alice@icloud.com");
    let saved_id = saved.account_id.clone();
    save_to_done(&mut state, saved);

    let current = session(&state);
    assert_eq!(current.heading(), "Welcome to M41L");
    assert_eq!(current.step_index(), 5);
    assert_eq!(current.total(), 5);
    assert!(!current.back_available());
    assert_eq!(current.primary_label(), "Inbox");
    assert_eq!(
        crate::app::onboarding::copy::DONE_DESCRIPTION,
        "Account connected. Inbox is syncing."
    );

    // Search and filters left over from the v1 mailbox are cleared on landing.
    state.mailbox.scope = MailboxScope::AllMailboxes;
    state.mailbox.folder = StandardFolder::Junk;
    state.mailbox.search_query = String::from("leftover");
    state.mailbox.unread_only = true;
    state.mailbox.starred_only = true;

    let task = state.update(Message::OnboardingInboxPressed);
    assert!(task.units() > 0, "landing reloads the scoped Inbox");
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    assert!(state.onboarding.is_none());
    assert_eq!(state.mailbox.scope, MailboxScope::Account(saved_id));
    assert_eq!(state.mailbox.folder, StandardFolder::Inbox);
    assert!(state.mailbox.search_query.is_empty());
    assert!(!state.mailbox.unread_only);
    assert!(!state.mailbox.starred_only);
    assert!(state.mailbox.heading_focused);
    assert_eq!(
        state.surface_focus,
        Some(SurfaceFocus::Mailbox(MailboxFocus::Folder)),
        "landing focuses the Inbox heading trigger"
    );
    // The ring clears when focus leaves the heading, including arrow-key row navigation.
    apply(&mut state, Message::SurfaceFocusMove(1));
    assert!(!state.mailbox.heading_focused);
    state.mailbox.heading_focused = true;
    apply(&mut state, Message::MailboxFocusRowMove(1));
    assert!(
        !state.mailbox.heading_focused,
        "row navigation drops the heading focus ring"
    );
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_done_does_not_claim_custom_domain() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-done-domain").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@custom-domain.example", "secret-pass");
    ready_connection(&mut state);
    let mut saved = dummy_account();
    saved.smtp_username = String::from("login@other-host.example");
    save_to_done(&mut state, saved);
    assert_eq!(
        session(&state).done_address(),
        "alice@custom-domain.example"
    );
    let body = crate::app::onboarding::copy::DONE_DESCRIPTION;
    assert!(!body.to_ascii_lowercase().contains("custom domain"));
    assert!(!body.to_ascii_lowercase().contains("ready"));
    assert_eq!(
        crate::app::onboarding::copy::connected_account("alice@custom-domain.example"),
        "Connected account, alice@custom-domain.example"
    );
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_inbox_skeleton_gate() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-skeleton").await;
    to_provider(&mut state);
    to_email(&mut state);
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    ready_connection(&mut state);
    save_to_done(&mut state, pending_sync_account());
    apply(&mut state, Message::OnboardingInboxPressed);

    // Pending initial sync with an empty cache: skeleton, no visible text, accessible Loading.
    state.mailbox.page_loaded = true;
    state.mailbox.page_loading = false;
    state.mailbox.draft_page_loading = false;
    state.mailbox.page = ThreadListPage::default();
    assert!(state.is_initial_sync_skeleton_active());
    assert!(!state.is_all_clear_visible());
    assert!(state.mailbox_stream_skeleton_active());
    assert_eq!(state.mailbox_skeleton_label(), Some("Loading"));
    assert!(
        state.has_active_loading(),
        "the syncing skeleton is the active loading state"
    );

    // Completed initial sync with zero Threads: All Clear, no skeleton.
    if let Some(account) = state.snapshot.accounts.first_mut() {
        account.initial_sync_completed = true;
    }
    state.mailbox.page_loading = false;
    state.mailbox.draft_page_loading = false;
    assert!(!state.is_initial_sync_skeleton_active());
    assert!(state.is_all_clear_visible());
    assert_eq!(state.mailbox_skeleton_label(), None);
    assert!(!state.has_active_loading());
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_back_cancel_close() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-back").await;
    // FirstRun: Welcome is not a Back target.
    apply(&mut state, Message::OnboardingBack);
    assert_eq!(session(&state).step, Step::Welcome);
    to_provider(&mut state);
    apply(&mut state, Message::OnboardingBack);
    assert_eq!(session(&state).step, Step::Welcome);
    to_provider(&mut state);
    to_email(&mut state);
    apply(&mut state, Message::OnboardingBack);
    assert_eq!(session(&state).step, Step::Provider);
    to_email(&mut state);

    // Back during Testing returns to Email with both fields intact.
    fill_email(&mut state, "alice@icloud.com", "secret-pass");
    let _ = press(&mut state);
    let attempt = session(&state).connection_attempt_id;
    apply(&mut state, Message::OnboardingBack);
    assert_eq!(session(&state).step, Step::Email);
    assert_eq!(session(&state).email, "alice@icloud.com");
    assert_eq!(session(&state).password.expose_secret(), "secret-pass");
    apply(
        &mut state,
        Message::OnboardingProtocolTested(attempt, SetupProtocol::Imap, Ok(())),
    );
    assert_eq!(session(&state).imap, ProtocolState::Checking);

    // Window close drops the session; nothing is saved.
    let win = iced::window::Id::unique();
    state.window_id = Some(win);
    let close = state.update(Message::CloseRequested(win));
    assert!(state.shutting_down);
    assert!(close.units() > 0);
    shutdown(root, core).await;

    // AddAccount: Back on Provider leaves the flow with nothing saved.
    let (root2, _i2, _s2, core2, mut state2, creds2) = add_account("onb-back-add").await;
    apply(&mut state2, Message::OpenPreferences);
    apply(&mut state2, Message::OpenAddAccount);
    apply(&mut state2, Message::OnboardingBack);
    assert_eq!(state2.surface, ActiveSurface::MailboxList);
    assert!(state2.onboarding.is_none());
    assert!(creds2.is_empty());
    shutdown(root2, core2).await;
}

#[tokio::test]
async fn onboarding_last_account_removal_returns_welcome() {
    let (root, _imap, _smtp, core, mut state, _creds) = add_account("onb-last-removal").await;
    let account_id = state.snapshot.accounts[0].account_id.clone();
    apply(
        &mut state,
        Message::CoreControl(mail_core::service::CoreEvent::AccountRemoved(account_id)),
    );
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(session(&state).mode, SessionMode::FirstRun);
    assert_eq!(session(&state).step, Step::Welcome);
    assert_eq!(session(&state).step_index(), 1);
    assert!(state.snapshot.accounts.is_empty());
    shutdown(root, core).await;
}

// ---------------------------------------------------------------------------
// Baseline guards
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_edit_mode_regression() {
    let (root, _imap, _smtp, core, mut state, _creds) = add_account("onb-edit-mode").await;
    let account_id = state.snapshot.accounts[0].account_id.clone();
    apply(&mut state, Message::OpenPreferences);
    apply(&mut state, Message::OpenEditAccount(account_id));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.sign_in.is_edit());
    assert!(state.sign_in.password.expose_secret().is_empty());
    assert!(state.onboarding.is_none());
    let request = state
        .sign_in
        .build_update_request()
        .expect("update request");
    assert!(request.imap_password.is_none());
    assert!(request.smtp_password.is_none());
    let _ = state.view();
    shutdown(root, core).await;
}

#[tokio::test]
async fn onboarding_preferences_entry_points() {
    let (root, _imap, _smtp, core, mut state, _creds) = add_account("onb-pref-entry").await;
    let account_id = state.snapshot.accounts[0].account_id.clone();
    apply(&mut state, Message::OpenPreferences);
    apply(&mut state, Message::OpenAddAccount);
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    assert_eq!(session(&state).mode, SessionMode::AddAccount);
    apply(&mut state, Message::OnboardingBack);

    // Edit still opens the v1 single page from the same surface.
    apply(&mut state, Message::OpenEditAccount(account_id.clone()));
    assert_eq!(state.surface, ActiveSurface::SignIn);
    assert!(state.sign_in.is_edit());
    apply(&mut state, Message::CancelSignIn);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    // Test keeps its v1 route.
    let test = state.update(Message::TestAccountConnection(account_id));
    assert!(test.units() > 0);
    shutdown(root, core).await;
}

#[tokio::test]
async fn password_not_logged_or_persisted_before_save() {
    let (root, _imap, _smtp, core, mut state, creds) = first_run("onb-secrets").await;
    to_provider(&mut state);
    to_email(&mut state);
    apply(
        &mut state,
        Message::OnboardingEmailChanged(String::from("alice@icloud.com")),
    );
    apply(
        &mut state,
        Message::OnboardingPasswordChanged(SecretString::new(String::from(
            "super-secret-app-password",
        ))),
    );
    assert!(!format!("{:?}", session(&state)).contains("super-secret-app-password"));
    let _ = press(&mut state);
    assert_eq!(session(&state).step, Step::Connection);
    // Testing writes nothing.
    assert!(creds.is_empty());
    assert!(core.snapshot().await.expect("snap").accounts.is_empty());

    // Back drops the prepared request; the typed secret stays in memory only.
    apply(&mut state, Message::OnboardingBack);
    assert!(session(&state).prepared_request.is_none());
    assert_eq!(
        session(&state).password.expose_secret(),
        "super-secret-app-password"
    );
    assert!(creds.is_empty());
    shutdown(root, core).await;
}

#[tokio::test]
async fn oauth_is_limited_to_custom_note() {
    use crate::app::onboarding::copy;
    let note = copy::password_help(ProviderKind::Custom).note;
    assert!(note.contains("OAuth"));
    assert!(note.contains("not supported"));
    for provider in [
        ProviderKind::ICloud,
        ProviderKind::Gmail,
        ProviderKind::Fastmail,
    ] {
        assert!(!copy::password_help(provider).note.contains("OAuth"));
    }
    assert!(copy::password_help(ProviderKind::ICloud).link.is_some());
    assert!(copy::password_help(ProviderKind::Gmail).link.is_some());
    assert!(copy::password_help(ProviderKind::Custom).link.is_none());
    assert_eq!(
        HelpLink::AppleId.url(),
        "https://appleid.apple.com/account/manage"
    );
    assert_eq!(
        HelpLink::GoogleAppPasswords.url(),
        "https://myaccount.google.com/apppasswords"
    );
}

#[tokio::test]
async fn no_out_of_scope_features() {
    let (root, _imap, _smtp, core, mut state, _creds) = first_run("onb-scope").await;
    // No sixth step and no skippable Welcome.
    assert_eq!(session(&state).total(), 5);
    assert_eq!(state.onboarding_focus_stops().len(), 1);
    to_provider(&mut state);
    to_email(&mut state);
    assert_eq!(session(&state).total(), 5);
    assert_eq!(session(&state).progress().segments, 5);

    // Done offers only Inbox: no Back and no add-another.
    if let Some(session) = state.onboarding.as_mut() {
        session.step = Step::Done;
        session.saved_account = Some(dummy_account().account_id);
    }
    assert!(!session(&state).back_available());
    assert_eq!(state.onboarding_focus_stops().len(), 1);
    assert_eq!(session(&state).primary_label(), "Inbox");
    // Provider help carries no external link; only iCloud and Gmail have one.
    assert_eq!(crate::app::onboarding::copy::provider_help().2.len(), 4);
    assert!(
        crate::app::onboarding::copy::password_help(ProviderKind::Custom)
            .link
            .is_none()
    );
    // No server-side Drafts or new Preferences surface is reachable from onboarding.
    assert_eq!(state.surface, ActiveSurface::Onboarding);
    shutdown(root, core).await;
}
