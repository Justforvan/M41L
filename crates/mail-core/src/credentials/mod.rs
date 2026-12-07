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
        let store =
            windows_native_keyring_store::Store::new().map_err(|_| CoreError::Credentials {
                op: "init_store",
                reason: "store_init_failed",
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
        let _guard = CREDMAN_PROCESS_MUTEX
            .lock()
            .map_err(|_| CoreError::Credentials {
                op: "cred_set",
                reason: "mutex_poisoned",
            })?;
        let entry = self.build_entry(account_id, slot, "cred_set")?;
        entry
            .set_password(secret.expose_secret())
            .map_err(|err| map_keyring_error("cred_set", &err))
    }

    fn get(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<SecretString, CoreError> {
        let _guard = CREDMAN_PROCESS_MUTEX
            .lock()
            .map_err(|_| CoreError::Credentials {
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
        let _guard = CREDMAN_PROCESS_MUTEX
            .lock()
            .map_err(|_| CoreError::Credentials {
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
mod tests;
