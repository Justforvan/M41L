mod drafts;
mod edit;
mod edit_concurrency;
mod identities;
mod onboarding;
mod onboarding_setup;
mod outbox;
mod removal;
mod removal_races;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Notify;

use super::AccountRemovalHook;
use crate::credentials::{
    CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString,
};
use crate::domain::{AccountId, AddAccountRequest, ProviderKind, TlsMode};
use crate::error::CoreError;
use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};

struct StubImap {
    recorded: StdMutex<Vec<ConnectionParams>>,
    result: StdMutex<Result<(), CoreError>>,
}

impl StubImap {
    fn ok() -> Self {
        Self {
            recorded: StdMutex::new(Vec::new()),
            result: StdMutex::new(Ok(())),
        }
    }

    fn err(err: CoreError) -> Self {
        Self {
            recorded: StdMutex::new(Vec::new()),
            result: StdMutex::new(Err(err)),
        }
    }

    fn set_result(&self, res: Result<(), CoreError>) {
        *self.result.lock().expect("lock") = res;
    }

    fn clear_calls(&self) {
        self.recorded.lock().expect("lock").clear();
    }

    fn calls(&self) -> Vec<ConnectionParams> {
        self.recorded.lock().expect("lock").clone()
    }
}

impl ImapBackend for StubImap {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.recorded.lock().expect("lock").push(params.clone());
        let res = self.result.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

struct StubSmtp {
    recorded: StdMutex<Vec<ConnectionParams>>,
    result: StdMutex<Result<(), CoreError>>,
}

impl StubSmtp {
    fn ok() -> Self {
        Self {
            recorded: StdMutex::new(Vec::new()),
            result: StdMutex::new(Ok(())),
        }
    }

    fn err(err: CoreError) -> Self {
        Self {
            recorded: StdMutex::new(Vec::new()),
            result: StdMutex::new(Err(err)),
        }
    }

    fn set_result(&self, res: Result<(), CoreError>) {
        *self.result.lock().expect("lock") = res;
    }

    fn clear_calls(&self) {
        self.recorded.lock().expect("lock").clear();
    }

    fn calls(&self) -> Vec<ConnectionParams> {
        self.recorded.lock().expect("lock").clone()
    }
}

impl SmtpBackend for StubSmtp {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.recorded.lock().expect("lock").push(params.clone());
        let res = self.result.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

struct PausingHook {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl AccountRemovalHook for PausingHook {
    fn stop_and_drop_account<'a>(&'a self, _account_id: &'a AccountId) -> BoxFuture<'a, ()> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
        })
    }
}

struct PausingImap {
    pause_next: AtomicBool,
    calls: AtomicUsize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl PausingImap {
    fn new(entered: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self {
            pause_next: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            entered,
            release,
        }
    }
}

impl ImapBackend for PausingImap {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let should_pause = self.pause_next.swap(false, Ordering::SeqCst);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if should_pause {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        })
    }
}

struct CountingCreds {
    inner: InMemoryCredentialStore,
    set_calls: AtomicUsize,
}

impl CountingCreds {
    fn new() -> Self {
        Self {
            inner: InMemoryCredentialStore::new(),
            set_calls: AtomicUsize::new(0),
        }
    }
}

impl CredentialStore for CountingCreds {
    fn set(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
        secret: &SecretString,
    ) -> Result<(), CoreError> {
        self.set_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.set(account_id, slot, secret)
    }

    fn get(
        &self,
        account_id: &AccountId,
        slot: CredentialSlot,
    ) -> Result<SecretString, CoreError> {
        self.inner.get(account_id, slot)
    }

    fn delete(&self, account_id: &AccountId, slot: CredentialSlot) -> Result<(), CoreError> {
        self.inner.delete(account_id, slot)
    }
}

fn valid_icloud_request() -> AddAccountRequest {
    AddAccountRequest {
        provider_kind: ProviderKind::ICloud,
        display_name: String::from("  M41  "),
        from_email: String::from(" hello@m41domain.example "),
        imap_host: String::from(" imap.mail.me.com "),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from(" alice "),
        imap_password: SecretString::new("abcd-efgh-ijkl-mnop"),
        smtp_host: String::from(" smtp.mail.me.com "),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from(" alice@icloud.com "),
        smtp_password: SecretString::new("abcd-efgh-ijkl-mnop"),
    }
}
