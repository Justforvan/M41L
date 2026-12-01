//! RAII account-fencing and keyring rollback guards for `CoreHandle`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::OwnedMutexGuard;

use crate::credentials::{CredentialSlot, CredentialStore, SecretString};
use crate::domain::AccountId;
use crate::error::CoreError;

/// RAII guard removing `account_id` from `fenced_accounts` when removal finishes or aborts.
pub(super) struct AccountFenceGuard {
    fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
    account_id: AccountId,
}

impl AccountFenceGuard {
    pub(super) fn try_acquire(
        fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
        account_id: AccountId,
    ) -> Result<Self, CoreError> {
        let mut guard = fenced_accounts.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(account_id.clone()) {
            return Err(CoreError::Validation("Account removal in progress"));
        }
        drop(guard);
        Ok(Self {
            fenced_accounts,
            account_id,
        })
    }
}

impl Drop for AccountFenceGuard {
    fn drop(&mut self) {
        let mut guard = self
            .fenced_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.account_id);
    }
}

/// Per-slot keyring restoration plan (`None` = untouched, `Some(None)` = delete, `Some(Some(s))` = restore).
#[derive(Clone)]
pub(super) struct SlotRestore {
    pub(super) imap: Option<Option<SecretString>>,
    pub(super) smtp: Option<Option<SecretString>>,
}

impl SlotRestore {
    pub(super) fn delete_both() -> Self {
        Self {
            imap: Some(None),
            smtp: Some(None),
        }
    }

    pub(super) fn restore_slot(
        creds: &dyn CredentialStore,
        account_id: &AccountId,
        slot: CredentialSlot,
        target: &Option<Option<SecretString>>,
    ) {
        if let Some(prev) = target {
            match prev {
                Some(secret) => {
                    let _ = creds.set(account_id, slot, secret);
                }
                None => {
                    let _ = creds.delete(account_id, slot);
                }
            }
        }
    }

    pub(super) fn apply(&self, creds: &dyn CredentialStore, account_id: &AccountId) {
        Self::restore_slot(creds, account_id, CredentialSlot::ImapPass, &self.imap);
        Self::restore_slot(creds, account_id, CredentialSlot::SmtpPass, &self.smtp);
    }
}

pub(super) fn snapshot_slot(
    creds: &dyn CredentialStore,
    account_id: &AccountId,
    slot: CredentialSlot,
) -> Result<Option<SecretString>, CoreError> {
    match creds.get(account_id, slot) {
        Ok(secret) => Ok(Some(secret)),
        Err(CoreError::MissingCredentials { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Serializes keyring writes against drop-triggered rollback restores on cancellation.
pub(super) struct KeyringWriteSync {
    pub(super) cancelled: AtomicBool,
    pub(super) op_lock: StdMutex<()>,
}

impl KeyringWriteSync {
    pub(super) fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            op_lock: StdMutex::new(()),
        }
    }
}

/// Best-effort rollback guard restoring prior keyring slots if an async write is cancelled before commit dispatch.
pub(super) struct KeyringRollbackGuard {
    credentials: Arc<dyn CredentialStore>,
    account_id: AccountId,
    write_sync: Arc<KeyringWriteSync>,
    restore: SlotRestore,
    edit_guard: Option<OwnedMutexGuard<()>>,
    armed: bool,
}

impl KeyringRollbackGuard {
    pub(super) fn new(
        credentials: Arc<dyn CredentialStore>,
        account_id: AccountId,
        write_sync: Arc<KeyringWriteSync>,
        restore: SlotRestore,
        edit_guard: Option<OwnedMutexGuard<()>>,
    ) -> Self {
        Self {
            credentials,
            account_id,
            write_sync,
            restore,
            edit_guard,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) -> Option<OwnedMutexGuard<()>> {
        self.armed = false;
        self.edit_guard.take()
    }
}

impl Drop for KeyringRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.write_sync.cancelled.store(true, Ordering::SeqCst);
        let creds = Arc::clone(&self.credentials);
        let account_id = self.account_id.clone();
        let write_sync = Arc::clone(&self.write_sync);
        let restore = self.restore.clone();
        let edit_guard = self.edit_guard.take();
        let cleanup = move || {
            let _op = write_sync.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            restore.apply(&*creds, &account_id);
            drop(edit_guard);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}
