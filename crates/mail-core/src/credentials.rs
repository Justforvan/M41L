//! Zeroized secret wrapper and Windows Credential Manager port.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use zeroize::Zeroize;

use crate::domain::AccountId;
use crate::error::CoreError;

/// Maximum UTF-16 code units allowed before writing to Windows Credential Manager (`CredWriteW` cap).
pub const MAX_PASSWORD_UTF16_UNITS: usize = 1_000;

const KEYRING_SERVICE_PREFIX: &str = "m41-mail";

// Serialize all Windows Credential Manager calls process-wide to prevent multi-thread NoEntry races.
static CREDMAN_PROCESS_MUTEX: Mutex<()> = Mutex::new(());

/// Heap string zeroized on drop whose `Debug` and `Display` always emit `[REDACTED]`.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps `raw` in a zeroized secret container.
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Validates non-empty content, absence of CR/LF/NUL, and the Windows CredMan `<= 1,000` UTF-16 cap.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.0.is_empty() {
            return Err(CoreError::Validation("Password is required"));
        }
        if self.0.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
            return Err(CoreError::Validation(
                "Password contains invalid control characters",
            ));
        }
        if self.0.encode_utf16().count() > MAX_PASSWORD_UTF16_UNITS {
            return Err(CoreError::Validation(
                "Password exceeds 1000 UTF-16 code units",
            ));
        }
        Ok(())
    }

    /// Exposes the underlying secret strictly at protocol or keyring boundaries.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl Zeroize for SecretString {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Logical credential slot stored per account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialSlot {
    ImapPass,
    SmtpPass,
}

impl CredentialSlot {
    /// Canonical suffix used in keyring target names.
    pub const fn as_slot_str(self) -> &'static str {
        match self {
            Self::ImapPass => "imap_pass",
            Self::SmtpPass => "smtp_pass",
        }
    }

    /// Returns the canonical CredMan target name `m41-mail:<account_id>:<slot>`.
    pub fn target_name(self, account_id: &AccountId) -> String {
        format!(
            "{KEYRING_SERVICE_PREFIX}:{}:{}",
            account_id.as_str(),
            self.as_slot_str()
        )
    }
}

/// Abstract OS credential store port for IMAP and SMTP secrets.
pub trait CredentialStore: Send + Sync {
    /// Stores or replaces the password in `slot` for `account_id`.
    fn set(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
        secret: &SecretString,
    ) -> Result<(), CoreError>;

    /// Reads the stored password for `account_id` and `slot`.
    fn get(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<SecretString, CoreError>;

    /// Deletes the stored password; missing entries succeed idempotently.
    fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError>;
}

/// Process-mutex-serialized Windows Credential Manager adapter (`keyring-core` + `windows-native-keyring-store`).
pub struct WindowsCredentialStore {
    store: Arc<keyring_core::CredentialStore>,
}

impl WindowsCredentialStore {
    /// Creates a Windows Credential Manager store adapter.
    pub fn new() -> Result<Self, CoreError> {
        let store = windows_native_keyring_store::Store::new().map_err(|_| {
            CoreError::Credentials {
                op: "init_store",
                reason: "store_init_failed",
            }
        })?;
        Ok(Self { store })
    }

    #[cfg(test)]
    fn with_store(store: Arc<keyring_core::CredentialStore>) -> Self {
        Self { store }
    }

    fn build_entry(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
        op: &'static str,
    ) -> Result<keyring_core::Entry, CoreError> {
        let target = slot.target_name(account_id);
        let modifiers = HashMap::from([("target", target.as_str()), ("persistence", "Local")]);
        self.store
            .build(KEYRING_SERVICE_PREFIX, slot.as_slot_str(), Some(&modifiers))
            .map_err(|err| map_keyring_error(op, &err))
    }
}

impl CredentialStore for WindowsCredentialStore {
    fn set(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
        secret: &SecretString,
    ) -> Result<(), CoreError> {
        secret.validate()?;
        let _guard = CREDMAN_PROCESS_MUTEX.lock().map_err(|_| CoreError::Credentials {
            op: "cred_set",
            reason: "mutex_poisoned",
        })?;
        let entry = self.build_entry(account_id, slot, "cred_set")?;
        entry
            .set_password(secret.expose_secret())
            .map_err(|err| map_keyring_error("cred_set", &err))
    }

    fn get(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<SecretString, CoreError> {
        let _guard = CREDMAN_PROCESS_MUTEX.lock().map_err(|_| CoreError::Credentials {
            op: "cred_get",
            reason: "mutex_poisoned",
        })?;
        let entry = self.build_entry(account_id, slot, "cred_get")?;
        match entry.get_password() {
            Ok(raw) => Ok(SecretString::new(raw)),
            Err(keyring_core::Error::NoEntry) => Err(CoreError::MissingCredentials {
                account_id: account_id.clone(),
            }),
            Err(err) => Err(map_keyring_error("cred_get", &err)),
        }
    }

    fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
        let _guard = CREDMAN_PROCESS_MUTEX.lock().map_err(|_| CoreError::Credentials {
            op: "cred_delete",
            reason: "mutex_poisoned",
        })?;
        let entry = self.build_entry(account_id, slot, "cred_delete")?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(err) => Err(map_keyring_error("cred_delete", &err)),
        }
    }
}

fn map_keyring_error(op: &'static str, err: &keyring_core::Error) -> CoreError {
    let reason = match err {
        keyring_core::Error::NoEntry => "no_entry",
        keyring_core::Error::TooLong(_, _) => "too_long",
        keyring_core::Error::Invalid(_, _) => "invalid_specifier",
        keyring_core::Error::Ambiguous(_) => "ambiguous_entry",
        keyring_core::Error::BadEncoding(_) => "bad_encoding",
        keyring_core::Error::NoStorageAccess(_) => "no_storage_access",
        keyring_core::Error::PlatformFailure(_) => "platform_failure",
        keyring_core::Error::NotSupportedByStore(_) => "not_supported",
        _ => "keyring_error",
    };
    CoreError::Credentials { op, reason }
}

/// Isolated in-memory `CredentialStore` adapter for unit and integration tests (never touches Windows CredMan).
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct InMemoryCredentialStore {
    entries: Mutex<HashMap<String, SecretString>>,
    fail_on_set: Mutex<Option<CredentialSlot>>,
}

#[cfg(any(test, feature = "test-support"))]
impl InMemoryCredentialStore {
    /// Creates an empty in-memory credential store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures a deterministic write failure on `slot` for rollback testing.
    pub fn fail_writes_for(&self, slot: Option<CredentialSlot>) {
        if let Ok(mut guard) = self.fail_on_set.lock() {
            *guard = slot;
        }
    }

    /// Returns the number of stored credential slots (for test assertions).
    pub fn len(&self) -> usize {
        self.entries.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns `true` when zero credential slots are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl CredentialStore for InMemoryCredentialStore {
    fn set(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
        secret: &SecretString,
    ) -> Result<(), CoreError> {
        secret.validate()?;
        if let Ok(fail_slot) = self.fail_on_set.lock()
            && *fail_slot == Some(slot)
        {
            return Err(CoreError::Credentials {
                op: "cred_set",
                reason: "injected_write_failure",
            });
        }
        let mut guard = self.entries.lock().map_err(|_| CoreError::Credentials {
            op: "cred_set",
            reason: "mutex_poisoned",
        })?;
        guard.insert(slot.target_name(account_id), secret.clone());
        Ok(())
    }

    fn get(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<SecretString, CoreError> {
        let guard = self.entries.lock().map_err(|_| CoreError::Credentials {
            op: "cred_get",
            reason: "mutex_poisoned",
        })?;
        guard
            .get(&slot.target_name(account_id))
            .cloned()
            .ok_or_else(|| CoreError::MissingCredentials {
                account_id: account_id.clone(),
            })
    }

    fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
        let mut guard = self.entries.lock().map_err(|_| CoreError::Credentials {
            op: "cred_delete",
            reason: "mutex_poisoned",
        })?;
        guard.remove(&slot.target_name(account_id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CredentialSlot, CredentialStore, InMemoryCredentialStore, MAX_PASSWORD_UTF16_UNITS,
        SecretString, WindowsCredentialStore, map_keyring_error,
    };
    use crate::domain::AccountId;
    use crate::error::CoreError;

    #[test]
    fn secret_string_redacts_debug_and_display_and_enforces_utf16_limit() {
        let raw = "abcd-efgh-ijkl-mnop";
        let secret = SecretString::new(raw);
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains(raw));
        assert!(secret.validate().is_ok());

        // Empty password rejected.
        let empty = SecretString::new("");
        assert_eq!(
            empty.validate(),
            Err(CoreError::Validation("Password is required"))
        );

        // CR, LF, and NUL control characters rejected.
        for bad in ["pass\rword", "pass\nword", "pass\0word"] {
            assert_eq!(
                SecretString::new(bad).validate(),
                Err(CoreError::Validation(
                    "Password contains invalid control characters"
                ))
            );
        }

        // Exactly 1,000 UTF-16 code units (500 surrogate-pair emoji) succeeds.
        let exact_limit = SecretString::new("🔐".repeat(500));
        assert_eq!(exact_limit.expose_secret().encode_utf16().count(), MAX_PASSWORD_UTF16_UNITS);
        assert!(exact_limit.validate().is_ok());

        // 1,001 UTF-16 code units (500 surrogate-pair emoji + 'a') fails.
        let over_limit = SecretString::new(format!("{}a", "🔐".repeat(500)));
        assert_eq!(
            over_limit.expose_secret().encode_utf16().count(),
            MAX_PASSWORD_UTF16_UNITS + 1
        );
        assert_eq!(
            over_limit.validate(),
            Err(CoreError::Validation("Password exceeds 1000 UTF-16 code units"))
        );
    }

    #[test]
    fn target_name_and_in_memory_store_round_trip() {
        let acct = AccountId::new_v7();
        assert_eq!(
            CredentialSlot::ImapPass.target_name(&acct),
            format!("m41-mail:{}:imap_pass", acct.as_str())
        );
        assert_eq!(
            CredentialSlot::SmtpPass.target_name(&acct),
            format!("m41-mail:{}:smtp_pass", acct.as_str())
        );

        let store = InMemoryCredentialStore::new();
        let secret = SecretString::new("app-pass-1234");
        store.set(&acct, CredentialSlot::ImapPass, &secret).expect("set");
        let loaded = store.get(&acct, CredentialSlot::ImapPass).expect("get");
        assert_eq!(loaded.expose_secret(), "app-pass-1234");

        store.delete(&acct, CredentialSlot::ImapPass).expect("delete");
        // Second delete is idempotent.
        store.delete(&acct, CredentialSlot::ImapPass).expect("idempotent delete");
        assert_eq!(
            store.get(&acct, CredentialSlot::ImapPass).unwrap_err(),
            CoreError::MissingCredentials { account_id: acct }
        );
    }

    #[test]
    fn windows_store_builds_in_memory_entries_and_redacts_keyring_errors() {
        // Building entries is purely in-memory and never writes to Windows Credential Manager.
        let store = WindowsCredentialStore::new().expect("init windows store");
        let acct = AccountId::new_v7();
        let _imap_entry = store
            .build_entry(&acct, CredentialSlot::ImapPass, "cred_set")
            .expect("build imap entry");
        let _smtp_entry = store
            .build_entry(&acct, CredentialSlot::SmtpPass, "cred_set")
            .expect("build smtp entry");

        let cases = [
            (keyring_core::Error::NoEntry, "no_entry"),
            (
                keyring_core::Error::TooLong("secret".into(), 1000),
                "too_long",
            ),
            (
                keyring_core::Error::Invalid("target".into(), "secret-detail".into()),
                "invalid_specifier",
            ),
            (
                keyring_core::Error::Ambiguous(Vec::new()),
                "ambiguous_entry",
            ),
            (
                keyring_core::Error::BadEncoding(b"secret-bytes".to_vec()),
                "bad_encoding",
            ),
            (
                keyring_core::Error::NoStorageAccess(Box::new(std::io::Error::other("secret"))),
                "no_storage_access",
            ),
            (
                keyring_core::Error::PlatformFailure(Box::new(std::io::Error::other("secret"))),
                "platform_failure",
            ),
            (
                keyring_core::Error::NotSupportedByStore("secret".into()),
                "not_supported",
            ),
        ];

        for (err, expected_reason) in cases {
            let mapped = map_keyring_error("cred_op", &err);
            assert_eq!(
                mapped,
                CoreError::Credentials {
                    op: "cred_op",
                    reason: expected_reason,
                }
            );
            assert!(!mapped.to_string().contains("secret"));
        }
    }

    #[test]
    fn windows_store_set_get_delete_validate_no_entry_and_redact_errors() {
        use std::any::Any;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        use super::KEYRING_SERVICE_PREFIX;

        struct FakeCred {
            key: String,
            entries: Arc<Mutex<HashMap<String, Vec<u8>>>>,
            fail_ops: Arc<AtomicBool>,
        }

        impl keyring_core::api::CredentialApi for FakeCred {
            fn set_secret(&self, secret: &[u8]) -> keyring_core::Result<()> {
                if self.fail_ops.load(Ordering::SeqCst) {
                    return Err(keyring_core::Error::PlatformFailure(Box::new(
                        std::io::Error::other("raw-secret-failure"),
                    )));
                }
                self.entries
                    .lock()
                    .unwrap()
                    .insert(self.key.clone(), secret.to_vec());
                Ok(())
            }

            fn get_secret(&self) -> keyring_core::Result<Vec<u8>> {
                if self.fail_ops.load(Ordering::SeqCst) {
                    return Err(keyring_core::Error::NoStorageAccess(Box::new(
                        std::io::Error::other("raw-secret-failure"),
                    )));
                }
                self.entries
                    .lock()
                    .unwrap()
                    .get(&self.key)
                    .cloned()
                    .ok_or(keyring_core::Error::NoEntry)
            }

            fn delete_credential(&self) -> keyring_core::Result<()> {
                if self.fail_ops.load(Ordering::SeqCst) {
                    return Err(keyring_core::Error::PlatformFailure(Box::new(
                        std::io::Error::other("raw-secret-failure"),
                    )));
                }
                self.entries
                    .lock()
                    .unwrap()
                    .remove(&self.key)
                    .map(|_| ())
                    .ok_or(keyring_core::Error::NoEntry)
            }

            fn get_credential(&self) -> keyring_core::Result<Option<Arc<keyring_core::Credential>>> {
                Ok(None)
            }

            fn get_specifiers(&self) -> Option<(String, String)> {
                None
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        struct FakeStore {
            entries: Arc<Mutex<HashMap<String, Vec<u8>>>>,
            fail_ops: Arc<AtomicBool>,
        }

        impl keyring_core::api::CredentialStoreApi for FakeStore {
            fn vendor(&self) -> String {
                String::from("test")
            }

            fn id(&self) -> String {
                String::from("fake-win-cred")
            }

            fn build(
                &self,
                service: &str,
                user: &str,
                modifiers: Option<&HashMap<&str, &str>>,
            ) -> keyring_core::Result<keyring_core::Entry> {
                let target = modifiers
                    .and_then(|m| m.get("target").copied())
                    .expect("target modifier");
                let persistence = modifiers
                    .and_then(|m| m.get("persistence").copied())
                    .expect("persistence modifier");
                assert_eq!(service, KEYRING_SERVICE_PREFIX);
                assert_eq!(persistence, "Local");
                assert!(target.ends_with(user));
                Ok(keyring_core::Entry::new_with_credential(Arc::new(FakeCred {
                    key: target.to_owned(),
                    entries: Arc::clone(&self.entries),
                    fail_ops: Arc::clone(&self.fail_ops),
                })))
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let fail_ops = Arc::new(AtomicBool::new(false));
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let store = WindowsCredentialStore::with_store(Arc::new(FakeStore {
            entries: Arc::clone(&entries),
            fail_ops: Arc::clone(&fail_ops),
        }));
        let acct = AccountId::new_v7();

        // Missing slot maps NoEntry -> MissingCredentials in get and Ok(()) in delete.
        assert_eq!(
            store.get(&acct, CredentialSlot::ImapPass).unwrap_err(),
            CoreError::MissingCredentials {
                account_id: acct.clone(),
            }
        );
        store
            .delete(&acct, CredentialSlot::ImapPass)
            .expect("deleting unwritten slot is idempotent");

        // Pre-write validation rejects invalid password before touching store.
        assert_eq!(
            store
                .set(&acct, CredentialSlot::ImapPass, &SecretString::new("bad\r\n"))
                .unwrap_err(),
            CoreError::Validation("Password contains invalid control characters")
        );
        assert!(entries.lock().unwrap().is_empty());

        // Round-trip set -> get -> delete -> idempotent delete.
        store
            .set(&acct, CredentialSlot::ImapPass, &SecretString::new("win-secret-1"))
            .expect("set");
        assert_eq!(
            store
                .get(&acct, CredentialSlot::ImapPass)
                .expect("get")
                .expose_secret(),
            "win-secret-1"
        );
        store.delete(&acct, CredentialSlot::ImapPass).expect("delete");
        store
            .delete(&acct, CredentialSlot::ImapPass)
            .expect("second delete is idempotent");
        assert_eq!(
            store.get(&acct, CredentialSlot::ImapPass).unwrap_err(),
            CoreError::MissingCredentials {
                account_id: acct.clone(),
            }
        );

        // Underlying store failures propagate with redacted op + static reason.
        fail_ops.store(true, Ordering::SeqCst);
        let set_err = store
            .set(&acct, CredentialSlot::SmtpPass, &SecretString::new("ok-pass"))
            .unwrap_err();
        assert_eq!(
            set_err,
            CoreError::Credentials {
                op: "cred_set",
                reason: "platform_failure",
            }
        );
        assert!(!set_err.to_string().contains("raw-secret-failure"));

        let get_err = store.get(&acct, CredentialSlot::SmtpPass).unwrap_err();
        assert_eq!(
            get_err,
            CoreError::Credentials {
                op: "cred_get",
                reason: "no_storage_access",
            }
        );

        let del_err = store.delete(&acct, CredentialSlot::SmtpPass).unwrap_err();
        assert_eq!(
            del_err,
            CoreError::Credentials {
                op: "cred_delete",
                reason: "platform_failure",
            }
        );
    }

    #[test]
    fn windows_credential_store_uuidv7_round_trip_and_multibyte_1000_utf16_limit() {
        struct CredCleanupGuard<'a> {
            store: &'a WindowsCredentialStore,
            account_id: AccountId,
        }

        impl Drop for CredCleanupGuard<'_> {
            fn drop(&mut self) {
                let _ = self.store.delete(&self.account_id, CredentialSlot::ImapPass);
                let _ = self.store.delete(&self.account_id, CredentialSlot::SmtpPass);
            }
        }

        let store = WindowsCredentialStore::new().expect("init real windows credential store");
        let acct = AccountId::new_v7();
        let _cleanup = CredCleanupGuard {
            store: &store,
            account_id: acct.clone(),
        };

        // Missing slots return MissingCredentials.
        assert_eq!(
            store.get(&acct, CredentialSlot::ImapPass).unwrap_err(),
            CoreError::MissingCredentials {
                account_id: acct.clone(),
            }
        );
        assert_eq!(
            store.get(&acct, CredentialSlot::SmtpPass).unwrap_err(),
            CoreError::MissingCredentials {
                account_id: acct.clone(),
            }
        );

        // ASCII round-trip on ImapPass.
        let ascii_secret = SecretString::new("m41-real-credman-ascii-pass-!@#");
        store
            .set(&acct, CredentialSlot::ImapPass, &ascii_secret)
            .expect("set ascii imap_pass");
        assert_eq!(
            store
                .get(&acct, CredentialSlot::ImapPass)
                .expect("get ascii imap_pass")
                .expose_secret(),
            ascii_secret.expose_secret()
        );

        // Exact 1,000-UTF-16-unit multi-byte secret (surrogate pairs + BMP CJK) round-trips on SmtpPass.
        let multibyte_1000_raw = format!("{}{}", "🔐".repeat(250), "한".repeat(500));
        assert_eq!(
            multibyte_1000_raw.encode_utf16().count(),
            MAX_PASSWORD_UTF16_UNITS
        );
        let multibyte_1000 = SecretString::new(multibyte_1000_raw.clone());
        store
            .set(&acct, CredentialSlot::SmtpPass, &multibyte_1000)
            .expect("set 1000-utf16 multibyte smtp_pass");
        assert_eq!(
            store
                .get(&acct, CredentialSlot::SmtpPass)
                .expect("get 1000-utf16 multibyte smtp_pass")
                .expose_secret(),
            multibyte_1000_raw
        );

        // 1,001-UTF-16-unit secret is rejected by validation without overwriting the stored secret.
        let over_limit = SecretString::new(format!("{multibyte_1000_raw}a"));
        assert_eq!(
            over_limit.expose_secret().encode_utf16().count(),
            MAX_PASSWORD_UTF16_UNITS + 1
        );
        assert_eq!(
            store
                .set(&acct, CredentialSlot::SmtpPass, &over_limit)
                .unwrap_err(),
            CoreError::Validation("Password exceeds 1000 UTF-16 code units")
        );
        assert_eq!(
            store
                .get(&acct, CredentialSlot::SmtpPass)
                .expect("existing smtp_pass must remain intact after rejected write")
                .expose_secret(),
            multibyte_1000_raw
        );

        // Delete clears both slots and is idempotent.
        for slot in [CredentialSlot::ImapPass, CredentialSlot::SmtpPass] {
            store.delete(&acct, slot).expect("delete slot");
            store.delete(&acct, slot).expect("idempotent second delete");
            assert_eq!(
                store.get(&acct, slot).unwrap_err(),
                CoreError::MissingCredentials {
                    account_id: acct.clone(),
                }
            );
        }
    }
}
