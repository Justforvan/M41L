//! Static local provider presets (zero outbound network calls).

use crate::domain::{EnvelopeFromMode, ProviderKind, TlsMode};

/// Approved Rule 4 helper hint shown only when the `iCloud` preset is selected.
pub const ICLOUD_RULE4_HINT: &str = "Apple ID + App-Specific Password; set custom domain in From.";

/// All supported v1 provider kinds in UI display order.
pub const ALL_PROVIDERS: [ProviderKind; 4] = [
    ProviderKind::ICloud,
    ProviderKind::Fastmail,
    ProviderKind::Gmail,
    ProviderKind::Custom,
];

/// Fallback remote IMAP folder names when server Special-Use attributes are unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderFallbacks {
    pub sent: &'static str,
    pub archive: &'static str,
    pub trash: &'static str,
    pub junk: &'static str,
}

/// Static local connection, display, and quirk profile for a provider preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub provider_kind: ProviderKind,
    pub label: &'static str,
    /// Example address shown in the Sign In `Email` field.
    pub email_placeholder: &'static str,
    pub imap_host: &'static str,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub smtp_host: &'static str,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub auto_saves_sent: bool,
    pub envelope_from_mode: EnvelopeFromMode,
    pub require_icloud_smtp_domain: bool,
    pub folder_fallbacks: FolderFallbacks,
    pub hint: Option<&'static str>,
}

/// Returns the static local preset for `kind` with zero network I/O.
pub const fn preset_for(kind: ProviderKind) -> ProviderPreset {
    match kind {
        ProviderKind::ICloud => ProviderPreset {
            provider_kind: ProviderKind::ICloud,
            label: "iCloud",
            email_placeholder: "name@icloud.com",
            imap_host: "imap.mail.me.com",
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            smtp_host: "smtp.mail.me.com",
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            auto_saves_sent: true,
            envelope_from_mode: EnvelopeFromMode::SenderIdentity,
            require_icloud_smtp_domain: true,
            folder_fallbacks: FolderFallbacks {
                sent: "Sent Messages",
                archive: "Archive",
                trash: "Deleted Messages",
                junk: "Junk",
            },
            hint: Some(ICLOUD_RULE4_HINT),
        },
        ProviderKind::Fastmail => ProviderPreset {
            provider_kind: ProviderKind::Fastmail,
            label: "Fastmail",
            email_placeholder: "name@fastmail.com",
            imap_host: "imap.fastmail.com",
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            smtp_host: "smtp.fastmail.com",
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            auto_saves_sent: false,
            envelope_from_mode: EnvelopeFromMode::SenderIdentity,
            require_icloud_smtp_domain: false,
            folder_fallbacks: FolderFallbacks {
                sent: "Sent",
                archive: "Archive",
                trash: "Trash",
                junk: "Spam",
            },
            hint: None,
        },
        ProviderKind::Gmail => ProviderPreset {
            provider_kind: ProviderKind::Gmail,
            label: "Gmail",
            email_placeholder: "name@gmail.com",
            imap_host: "imap.gmail.com",
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            smtp_host: "smtp.gmail.com",
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            auto_saves_sent: true,
            envelope_from_mode: EnvelopeFromMode::SenderIdentity,
            require_icloud_smtp_domain: false,
            folder_fallbacks: FolderFallbacks {
                sent: "[Gmail]/Sent Mail",
                archive: "[Gmail]/All Mail",
                trash: "[Gmail]/Trash",
                junk: "[Gmail]/Spam",
            },
            hint: None,
        },
        ProviderKind::Custom => ProviderPreset {
            provider_kind: ProviderKind::Custom,
            label: "Custom",
            email_placeholder: "name@domain.example",
            imap_host: "",
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            smtp_host: "",
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            auto_saves_sent: false,
            envelope_from_mode: EnvelopeFromMode::SenderIdentity,
            require_icloud_smtp_domain: false,
            folder_fallbacks: FolderFallbacks {
                sent: "Sent",
                archive: "Archive",
                trash: "Trash",
                junk: "Junk",
            },
            hint: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{ALL_PROVIDERS, FolderFallbacks, ICLOUD_RULE4_HINT, preset_for};
    use crate::domain::{EnvelopeFromMode, ProviderKind, TlsMode};

    #[test]
    fn static_presets_match_exact_provider_profiles() {
        assert_eq!(ALL_PROVIDERS.len(), 4);

        let icloud = preset_for(ProviderKind::ICloud);
        assert_eq!(icloud.email_placeholder, "name@icloud.com");
        assert_eq!(icloud.imap_host, "imap.mail.me.com");
        assert_eq!(icloud.imap_port, 993);
        assert_eq!(icloud.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(icloud.smtp_host, "smtp.mail.me.com");
        assert_eq!(icloud.smtp_port, 587);
        assert_eq!(icloud.smtp_tls_mode, TlsMode::RequiredStartTls);
        assert!(icloud.auto_saves_sent);
        assert_eq!(icloud.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert!(icloud.require_icloud_smtp_domain);
        assert_eq!(
            icloud.folder_fallbacks,
            FolderFallbacks {
                sent: "Sent Messages",
                archive: "Archive",
                trash: "Deleted Messages",
                junk: "Junk",
            }
        );
        assert_eq!(icloud.hint, Some(ICLOUD_RULE4_HINT));

        let fastmail = preset_for(ProviderKind::Fastmail);
        assert_eq!(fastmail.email_placeholder, "name@fastmail.com");
        assert_eq!(fastmail.imap_host, "imap.fastmail.com");
        assert_eq!(fastmail.imap_port, 993);
        assert_eq!(fastmail.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(fastmail.smtp_host, "smtp.fastmail.com");
        assert_eq!(fastmail.smtp_port, 465);
        assert_eq!(fastmail.smtp_tls_mode, TlsMode::ImplicitTls);
        assert!(!fastmail.auto_saves_sent);
        assert_eq!(fastmail.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert!(!fastmail.require_icloud_smtp_domain);
        assert_eq!(
            fastmail.folder_fallbacks,
            FolderFallbacks {
                sent: "Sent",
                archive: "Archive",
                trash: "Trash",
                junk: "Spam",
            }
        );
        assert_eq!(fastmail.hint, None);

        let gmail = preset_for(ProviderKind::Gmail);
        assert_eq!(gmail.email_placeholder, "name@gmail.com");
        assert_eq!(gmail.imap_host, "imap.gmail.com");
        assert_eq!(gmail.imap_port, 993);
        assert_eq!(gmail.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(gmail.smtp_host, "smtp.gmail.com");
        assert_eq!(gmail.smtp_port, 587);
        assert_eq!(gmail.smtp_tls_mode, TlsMode::RequiredStartTls);
        assert!(gmail.auto_saves_sent);
        assert_eq!(gmail.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert!(!gmail.require_icloud_smtp_domain);
        assert_eq!(
            gmail.folder_fallbacks,
            FolderFallbacks {
                sent: "[Gmail]/Sent Mail",
                archive: "[Gmail]/All Mail",
                trash: "[Gmail]/Trash",
                junk: "[Gmail]/Spam",
            }
        );
        assert_eq!(gmail.hint, None);

        let custom = preset_for(ProviderKind::Custom);
        assert_eq!(custom.email_placeholder, "name@domain.example");
        assert_eq!(custom.imap_host, "");
        assert_eq!(custom.imap_port, 993);
        assert_eq!(custom.imap_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(custom.smtp_host, "");
        assert_eq!(custom.smtp_port, 587);
        assert_eq!(custom.smtp_tls_mode, TlsMode::RequiredStartTls);
        assert!(!custom.auto_saves_sent);
        assert_eq!(custom.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert!(!custom.require_icloud_smtp_domain);
        assert_eq!(
            custom.folder_fallbacks,
            FolderFallbacks {
                sent: "Sent",
                archive: "Archive",
                trash: "Trash",
                junk: "Junk",
            }
        );
        assert_eq!(custom.hint, None);
    }

    #[test]
    fn every_provider_has_a_distinct_email_placeholder() {
        let mut seen = HashSet::new();

        for kind in ALL_PROVIDERS {
            let placeholder = preset_for(kind).email_placeholder;
            assert!(!placeholder.is_empty(), "{kind:?} placeholder is empty");
            assert!(placeholder.contains('@'), "{kind:?} placeholder has no @");
            assert!(
                seen.insert(placeholder),
                "duplicate placeholder for {kind:?}: {placeholder}"
            );
        }
    }
}
