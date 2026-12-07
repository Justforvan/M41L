//! The only strings the five onboarding screens and the help modal render.
//!
//! Visible copy is orientation only; every accessible sentence lives here or in the modal.
//! A copy deck is data: some keys are asserted by tests rather than painted.

#![allow(dead_code)]

use mail_core::domain::{ProviderKind, TlsMode};
use mail_core::presets::preset_for;

use super::failure::{FailureMessage, SaveLayer, SetupField};
pub const GROUP_LABEL: &str = "Setup progress";
pub const BACK: &str = "Back";
pub const CLOSE: &str = "Close";
pub const DONE: &str = "Done";
pub const START: &str = "Start";
pub const CONTINUE: &str = "Continue";
pub const TESTING: &str = "Testing";
pub const SAVING: &str = "Saving";
pub const RETRY: &str = "Retry";
pub const INBOX: &str = "Inbox";
pub const EDIT_DETAILS: &str = "Edit details";
pub const CHECKING: &str = "Checking";
pub const VERIFIED: &str = "Verified";
pub const FAILED: &str = "Failed";
pub const IMAP: &str = "IMAP";
pub const SMTP: &str = "SMTP";
pub const ADVANCED: &str = "Advanced";
pub const USERNAME: &str = "Username";
pub const PASSWORD: &str = "Password";

pub const WELCOME_HEADING: &str = "Set up your mail";
pub const WELCOME_DESCRIPTION: &str = "Connect your first account. It takes about a minute. M41L talks to your provider directly, with no cloud and no telemetry.";
pub const PROVIDER_HEADING: &str = "Provider";
pub const SERVER_HEADING: &str = "Server";
pub const EMAIL_HEADING: &str = "Email";
pub const CONNECTION_HEADING: &str = "Connection";
pub const DONE_HEADING: &str = "Welcome to M41L";
pub const DONE_DESCRIPTION: &str = "Account connected. Inbox is syncing.";

pub const ADVANCED_TOGGLE_NAME: &str = "Advanced server settings";
pub const BACK_TO_PROVIDERS: &str = "Back to providers";
pub const WHICH_PROVIDER: &str = "Which provider?";
pub const WHICH_PASSWORD: &str = "Which password do I use?";
pub const CONNECTION_HELP: &str = "Connection help";
pub const SAVE_HELP: &str = "Save help";
pub const IMAP_HOST: &str = "IMAP host";
pub const SMTP_HOST: &str = "SMTP host";
pub const IMAP_PORT: &str = "IMAP port";
pub const SMTP_PORT: &str = "SMTP port";
pub const IMAP_SECURITY: &str = "IMAP security";
pub const SMTP_SECURITY: &str = "SMTP security";
pub const IMAP_USERNAME: &str = "IMAP username";
pub const SMTP_USERNAME: &str = "SMTP username";
pub const IMAP_PASSWORD: &str = "IMAP password";
pub const SMTP_PASSWORD: &str = "SMTP password";
pub const OPTIONAL_FALLBACK: &str = "Optional. Uses the step 3 password when empty.";
pub const PRIMARY_FALLBACK_DESCRIPTION: &str =
    "Used for any protocol without an Advanced password.";
pub const PRIMARY_OPTIONAL_DESCRIPTION: &str = "Required unless both Advanced passwords are set.";
pub const SHOW_PASSWORD: &str = "Show password";
pub const HIDE_PASSWORD: &str = "Hide password";
pub const SHOW_IMAP_PASSWORD: &str = "Show IMAP password";
pub const HIDE_IMAP_PASSWORD: &str = "Hide IMAP password";
pub const SHOW_SMTP_PASSWORD: &str = "Show SMTP password";
pub const HIDE_SMTP_PASSWORD: &str = "Hide SMTP password";
pub const ENCRYPTED_DESCRIPTION: &str = "Both connections are encrypted.";
pub const SAVE_DESCRIPTION: &str = "Your password is saved when you continue.";

pub const COPY_EMAIL: &str = "Copy email";
pub const COPIED: &str = "Copied";
pub const COPY_EMAIL_EMPTY: &str = "Enter your email first";
pub const SECURITY_LINE: &str = "Stored in Windows Credential Manager, never in a file.";
pub const SAVE_NOT_SAVED: &str = "Your account wasn't saved.";
pub const SAVE_TITLE: &str = "Couldn't save the account";
pub const ERROR_TITLE: &str = "Connection";

/// Exact provider URL opened from the password modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpLink {
    AppleId,
    GoogleAppPasswords,
}

impl HelpLink {
    pub const fn url(self) -> &'static str {
        match self {
            Self::AppleId => "https://appleid.apple.com/account/manage",
            Self::GoogleAppPasswords => "https://myaccount.google.com/apppasswords",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::AppleId => "Open Apple ID",
            Self::GoogleAppPasswords => "Open Google app passwords",
        }
    }
}

/// One provider row inside the Provider help modal.
pub struct ProviderHelpRow {
    pub name: &'static str,
    pub hint: &'static str,
}

/// Provider help title, intro, and the four provider rows.
pub fn provider_help() -> (&'static str, &'static str, [ProviderHelpRow; 4]) {
    (
        WHICH_PROVIDER,
        "The address after the @ usually decides. If you use a custom domain, check who hosts the mailbox.",
        [
            ProviderHelpRow {
                name: provider_label(ProviderKind::ICloud),
                hint: provider_hint(ProviderKind::ICloud),
            },
            ProviderHelpRow {
                name: provider_label(ProviderKind::Fastmail),
                hint: provider_hint(ProviderKind::Fastmail),
            },
            ProviderHelpRow {
                name: provider_label(ProviderKind::Gmail),
                hint: provider_hint(ProviderKind::Gmail),
            },
            ProviderHelpRow {
                name: provider_label(ProviderKind::Custom),
                hint: provider_hint(ProviderKind::Custom),
            },
        ],
    )
}

/// Password help modal content for one provider.
pub struct PasswordHelp {
    pub title: &'static str,
    pub intro: &'static str,
    pub steps: [&'static str; 4],
    pub note: &'static str,
    pub security: &'static str,
    pub link: Option<HelpLink>,
}

/// Returns the fixed password help content; never paraphrased per provider.
pub fn password_help(provider: ProviderKind) -> PasswordHelp {
    let security = SECURITY_LINE;
    match provider {
        ProviderKind::ICloud => PasswordHelp {
            title: "Get an app-specific password from Apple",
            intro: "Apple does not accept your regular Apple ID password in mail apps. Create a one-time app-specific password instead.",
            steps: [
                "Sign in to appleid.apple.com.",
                "Under Sign-In and Security, choose App-Specific Passwords.",
                "Create one named \"M41L\" and copy it.",
                "Paste it into the password field here.",
            ],
            note: "Two-factor authentication must be on. The password looks like xxxx-xxxx-xxxx-xxxx and Apple shows it only once.",
            security,
            link: Some(HelpLink::AppleId),
        },
        ProviderKind::Gmail => PasswordHelp {
            title: "Get an app password from Google",
            intro: "Google issues app passwords only after 2-Step Verification is on.",
            steps: [
                "Turn on 2-Step Verification for your Google account.",
                "Open myaccount.google.com/apppasswords.",
                "Create one named \"M41L\" and copy the 16-character password.",
                "Paste it into the password field here.",
            ],
            note: "Advanced Protection and some work accounts block app passwords. If the page is unavailable, ask your administrator.",
            security,
            link: Some(HelpLink::GoogleAppPasswords),
        },
        ProviderKind::Fastmail => PasswordHelp {
            title: "Get an app password from Fastmail",
            intro: "A Fastmail app password lets M41L use IMAP and SMTP without your main password.",
            steps: [
                "Open Fastmail Settings.",
                "Go to Privacy & Security, then App passwords.",
                "Create one named \"M41L\" with IMAP/SMTP access.",
                "Copy it and paste it here.",
            ],
            note: "Copy the whole password. Fastmail does not show it again.",
            security,
            link: None,
        },
        ProviderKind::Custom => PasswordHelp {
            title: "Find your mail password",
            intro: "Your provider decides which password IMAP and SMTP accept.",
            steps: [
                "Search your provider's help for \"IMAP\" and \"app password\".",
                "If app passwords are offered, create one named \"M41L\".",
                "Otherwise use the password you sign in to webmail with.",
                "Paste it here.",
            ],
            note: "M41L supports IMAP and SMTP only. Providers that require OAuth sign-in are not supported in this version.",
            security,
            link: None,
        },
    }
}

/// First line of an auth-failure password modal.
pub fn auth_first_line(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ICloud => {
            "Apple rejected this password. Use an app-specific password, not your Apple ID password."
        }
        ProviderKind::Gmail => {
            "Google rejected this password. Use the 16-character app password, not your Google password."
        }
        ProviderKind::Fastmail => "Fastmail rejected this address or password.",
        ProviderKind::Custom => "The server rejected this username or password.",
    }
}

/// Visible provider label; reuses the preset table rather than a second copy.
pub fn provider_label(provider: ProviderKind) -> &'static str {
    preset_for(provider).label
}

/// Accessible provider hint shown on the tile and in the Provider modal.
pub fn provider_hint(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ICloud => "Apple ID and an app-specific password.",
        ProviderKind::Fastmail => "Fastmail address and password.",
        ProviderKind::Gmail => "Google account and an app password; 2-Step Verification first.",
        ProviderKind::Custom => "Any IMAP/SMTP server, including a domain your host runs.",
    }
}

/// Accessible provider sentence carried by the Email step kicker.
pub fn provider_sentence(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ICloud => {
            "Use your Apple ID email and an app-specific password. Your regular Apple ID password won't work."
        }
        ProviderKind::Fastmail => "Use your Fastmail address and password.",
        ProviderKind::Gmail => {
            "Use your Google address and an app password. Google requires 2-Step Verification first."
        }
        ProviderKind::Custom => {
            "Use the username and password your provider requires for IMAP and SMTP."
        }
    }
}

/// Visible password field name for a provider.
pub fn password_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ICloud => "App-specific password",
        ProviderKind::Gmail => "App password",
        ProviderKind::Fastmail | ProviderKind::Custom => PASSWORD,
    }
}

/// Accessible example for the Email field; never a visible placeholder.
pub fn email_example(provider: ProviderKind) -> &'static str {
    preset_for(provider).email_placeholder
}

/// Advisory chip accessible sentence for a different known consumer provider.
pub fn mismatch_sentence(provider: ProviderKind) -> String {
    let label = provider_label(provider);
    format!("This looks like a {label} address. Use {label}.")
}

/// Accessible description for the Done screen's connected address.
pub fn connected_account(email: &str) -> String {
    format!("Connected account, {email}")
}

/// The mapped sentence for a failure message key.
pub fn failure_sentence(message: &FailureMessage) -> String {
    match message {
        FailureMessage::ICloudAuth => auth_first_line(ProviderKind::ICloud).to_owned(),
        FailureMessage::GmailAuth => auth_first_line(ProviderKind::Gmail).to_owned(),
        FailureMessage::FastmailAuth => auth_first_line(ProviderKind::Fastmail).to_owned(),
        FailureMessage::CustomAuth => auth_first_line(ProviderKind::Custom).to_owned(),
        FailureMessage::SmtpOnlyAuth => "IMAP worked, but SMTP rejected the password.".to_owned(),
        FailureMessage::Tls => {
            "The secure connection failed. Check the port and TLS mode.".to_owned()
        }
        FailureMessage::Unreachable { host } => {
            format!("Couldn't reach {host}. Check your connection and the server address.")
        }
        FailureMessage::Timeout => "The server didn't answer in time.".to_owned(),
        FailureMessage::CredentialSave => {
            "Windows Credential Manager didn't accept the password.".to_owned()
        }
        FailureMessage::DeviceSave => "Couldn't save the account on this device.".to_owned(),
        FailureMessage::EmailValidation => "Enter your full email address.".to_owned(),
        FailureMessage::PasswordValidation => "Enter the password from your provider.".to_owned(),
        FailureMessage::ImapPasswordValidation => "Enter a valid IMAP password.".to_owned(),
        FailureMessage::SmtpPasswordValidation => "Enter a valid SMTP password.".to_owned(),
        FailureMessage::DuplicateAccount => "This account is already set up.".to_owned(),
        FailureMessage::ServerValidation(field) => field_sentence(*field).to_owned(),
    }
}

/// Accessible local-validation sentence for one field.
pub fn field_sentence(field: SetupField) -> &'static str {
    match field {
        SetupField::Email => "Enter your full email address.",
        SetupField::Password => "Enter the password from your provider.",
        SetupField::ImapHost => "Enter the IMAP server address.",
        SetupField::SmtpHost => "Enter the SMTP server address.",
        SetupField::ImapPort => "Enter a valid IMAP port.",
        SetupField::SmtpPort => "Enter a valid SMTP port.",
        SetupField::ImapUsername => "Enter the IMAP username.",
        SetupField::SmtpUsername => "Enter the SMTP username.",
        SetupField::ImapPassword => "Enter a valid IMAP password.",
        SetupField::SmtpPassword => "Enter a valid SMTP password.",
        SetupField::ImapTls | SetupField::SmtpTls => "Select a TLS mode.",
    }
}

/// Save-failure layer sentence.
pub fn save_layer_sentence(layer: SaveLayer) -> &'static str {
    match layer {
        SaveLayer::Credentials => "Windows Credential Manager didn't accept the password.",
        SaveLayer::Device => "Couldn't save the account on this device.",
    }
}

/// The local validation key for a field.
pub fn failure_message_for_field(field: SetupField) -> FailureMessage {
    match field {
        SetupField::Email => FailureMessage::EmailValidation,
        SetupField::Password => FailureMessage::PasswordValidation,
        SetupField::ImapPassword => FailureMessage::ImapPasswordValidation,
        SetupField::SmtpPassword => FailureMessage::SmtpPasswordValidation,
        other => FailureMessage::ServerValidation(other),
    }
}

/// Visible TLS mode label.
pub fn tls_label(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::ImplicitTls => "Implicit TLS",
        TlsMode::RequiredStartTls => "Required STARTTLS",
    }
}

/// The approved visible strings on the five onboarding screens.
///
/// Conditional error words and Custom Advanced values appear only in their states.
pub(crate) const VISIBLE_ALLOWLIST: &[&str] = &[
    GROUP_LABEL,
    BACK,
    START,
    CONTINUE,
    TESTING,
    SAVING,
    RETRY,
    INBOX,
    EDIT_DETAILS,
    CHECKING,
    VERIFIED,
    FAILED,
    "TLS",
    "Save",
    IMAP,
    SMTP,
    ADVANCED,
    USERNAME,
    PASSWORD,
    WELCOME_HEADING,
    PROVIDER_HEADING,
    SERVER_HEADING,
    EMAIL_HEADING,
    CONNECTION_HEADING,
    DONE_HEADING,
    "iCloud",
    "Fastmail",
    "Gmail",
    "Custom",
    "Email",
    "App-specific password",
    "App password",
    "Implicit TLS",
    "Required STARTTLS",
];

/// Copies of the copy deck's forbidden visible strings, asserted absent from the screens.
pub(crate) const FORBIDDEN_VISIBLE: &[&str] = &[
    "Choose your provider",
    "Testing your connection",
    "Your Inbox is ready",
    "Go to Inbox",
    "Get started",
    "Try again",
    "Both connections are encrypted.",
    "Your password is saved when you continue.",
    "This usually takes a few seconds.",
    "The server is taking a while to answer.",
    "Show",
    "Hide",
    "Which password do I use?",
    "Which provider?",
    "Back to providers",
];
