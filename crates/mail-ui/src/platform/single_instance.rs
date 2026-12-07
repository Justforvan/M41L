//! SID-scoped Windows single-instance named mutex guard.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use ring::digest::{SHA256, digest};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

use mail_core::storage_paths::current_user_sid_bytes;

const MUTEX_PREFIX: &str = r"Local\dev.m41.mail.single_instance.";

/// Errors returned while acquiring the SID-scoped single-instance mutex.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SingleInstanceError {
    /// Another instance for the same Windows user SID already holds the mutex.
    #[error("another instance of m41 mail is already running for this user")]
    AlreadyRunning,

    /// Resolving the current Windows user SID failed.
    #[error("failed to resolve current user SID: {0}")]
    SidLookup(&'static str),

    /// Creating the Win32 named mutex failed.
    #[error("failed to create Win32 mutex (win32={code:#010x})")]
    Win32 { code: u32 },
}

/// SHA-256 hex over the raw `TOKEN_USER` SID bytes, shared by the mutex and pipe names.
pub(crate) fn sid_hash_hex(sid_bytes: &[u8]) -> String {
    let hash = digest(&SHA256, sid_bytes);
    let mut hex = String::with_capacity(hash.as_ref().len() * 2);
    for byte in hash.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// RAII handle holding the SID-scoped `Local\dev.m41.mail.single_instance.<sid_hash>` mutex.
pub struct SingleInstanceGuard {
    handle: HANDLE,
    #[allow(dead_code)]
    mutex_name: String,
}

impl SingleInstanceGuard {
    /// Acquires the process single-instance mutex scoped to the current Windows `TOKEN_USER` SID.
    pub fn acquire() -> Result<Self, SingleInstanceError> {
        let sid_bytes =
            current_user_sid_bytes().map_err(|_| SingleInstanceError::SidLookup("token_user"))?;
        Self::acquire_with_prefix(MUTEX_PREFIX, &sid_bytes)
    }

    /// Computes the canonical `Local\dev.m41.mail.single_instance.<sid_hash>` name from SID bytes.
    pub fn mutex_name_for_sid(prefix: &str, sid_bytes: &[u8]) -> String {
        format!("{prefix}{}", sid_hash_hex(sid_bytes))
    }

    fn acquire_with_prefix(prefix: &str, sid_bytes: &[u8]) -> Result<Self, SingleInstanceError> {
        let mutex_name = Self::mutex_name_for_sid(prefix, sid_bytes);
        let wide: Vec<u16> = OsStr::new(&mutex_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is null-terminated; handle is closed cleanly if already owned or on Drop.
        let handle =
            unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.map_err(|err| {
                SingleInstanceError::Win32 {
                    code: err.code().0 as u32,
                }
            })?;

        // SAFETY: `GetLastError` checks immediately whether `CreateMutexW` opened an existing object.
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            // SAFETY: Close the duplicate handle before rejecting the secondary launch.
            let _ = unsafe { CloseHandle(handle) };
            return Err(SingleInstanceError::AlreadyRunning);
        }

        Ok(Self { handle, mutex_name })
    }

    /// Returns the resolved mutex object name.
    #[allow(dead_code)]
    pub fn mutex_name(&self) -> &str {
        &self.mutex_name
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Owned mutex handle acquired via `CreateMutexW`.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MUTEX_PREFIX, SingleInstanceError, SingleInstanceGuard};

    #[test]
    fn sid_mutex_name_is_deterministic_and_scoped() {
        let sid_a = b"S-1-5-21-1000-2000-3000-1001";
        let sid_b = b"S-1-5-21-1000-2000-3000-1002";

        let name_a1 = SingleInstanceGuard::mutex_name_for_sid(MUTEX_PREFIX, sid_a);
        let name_a2 = SingleInstanceGuard::mutex_name_for_sid(MUTEX_PREFIX, sid_a);
        let name_b = SingleInstanceGuard::mutex_name_for_sid(MUTEX_PREFIX, sid_b);

        assert_eq!(name_a1, name_a2);
        assert_ne!(name_a1, name_b);
        assert!(name_a1.starts_with(r"Local\dev.m41.mail.single_instance."));
        assert_eq!(
            name_a1.len(),
            r"Local\dev.m41.mail.single_instance.".len() + 64
        );
    }

    #[test]
    fn duplicate_mutex_acquisition_reports_already_running_until_dropped() {
        let test_prefix = format!(
            r"Local\dev.m41.mail.test.{}.",
            mail_core::domain::AccountId::new_v7()
        );
        let sid = mail_core::storage_paths::current_user_sid_bytes().expect("current SID");

        let first = SingleInstanceGuard::acquire_with_prefix(&test_prefix, &sid)
            .expect("first acquisition succeeds");

        let second = SingleInstanceGuard::acquire_with_prefix(&test_prefix, &sid);
        assert!(
            matches!(second, Err(SingleInstanceError::AlreadyRunning)),
            "second acquisition must detect ERROR_ALREADY_EXISTS"
        );

        drop(first);

        let reacquired = SingleInstanceGuard::acquire_with_prefix(&test_prefix, &sid)
            .expect("reacquisition succeeds after drop");
        drop(reacquired);
    }
}
