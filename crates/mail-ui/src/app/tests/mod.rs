//! Shared test harnesses for `mail-ui` MVU state, modal, and persistence tests.

mod modal;
mod preferences;
mod removal;
mod sign_in;

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use iced::futures::StreamExt;
use iced_runtime::{Action, task};
use mail_core::credentials::InMemoryCredentialStore;
use mail_core::domain::{
    AccountId, AccountSummary, EnvelopeFromMode, ProviderKind, SyncInterval, TlsMode,
};
use mail_core::error::CoreError;
use mail_core::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use mail_core::service::CoreHandle;
use mail_core::storage_paths::AppPaths;

use super::Message;

struct MockImap(StdMutex<Result<(), CoreError>>);

impl MockImap {
    fn new(res: Result<(), CoreError>) -> Self {
        Self(StdMutex::new(res))
    }

    fn set(&self, res: Result<(), CoreError>) {
        *self.0.lock().expect("lock") = res;
    }
}

impl ImapBackend for MockImap {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        let res = self.0.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

struct MockSmtp(StdMutex<Result<(), CoreError>>);

impl MockSmtp {
    fn new(res: Result<(), CoreError>) -> Self {
        Self(StdMutex::new(res))
    }

    fn set(&self, res: Result<(), CoreError>) {
        *self.0.lock().expect("lock") = res;
    }
}

impl SmtpBackend for MockSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        let res = self.0.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

async fn boot_test_core(
    label: &str,
    imap: Result<(), CoreError>,
    smtp: Result<(), CoreError>,
) -> (PathBuf, AppPaths, Arc<InMemoryCredentialStore>, Arc<CoreHandle>) {
    let (root, paths, creds, _imap, _smtp, core) =
        boot_controllable_test_core(label, imap, smtp).await;
    (root, paths, creds, core)
}

async fn boot_controllable_test_core(
    label: &str,
    imap: Result<(), CoreError>,
    smtp: Result<(), CoreError>,
) -> (
    PathBuf,
    AppPaths,
    Arc<InMemoryCredentialStore>,
    Arc<MockImap>,
    Arc<MockSmtp>,
    Arc<CoreHandle>,
) {
    let root = std::env::temp_dir().join(format!("m41l-app-{label}-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let imap_stub = Arc::new(MockImap::new(imap));
    let smtp_stub = Arc::new(MockSmtp::new(smtp));
    let core = Arc::new(
        CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            imap_stub.clone(),
            smtp_stub.clone(),
        )
        .await
        .expect("boot isolated test core"),
    );
    (root, paths, creds, imap_stub, smtp_stub, core)
}

async fn drive_single_task(task_val: iced::Task<Message>) -> Action<Message> {
    let mut stream = task::into_stream(task_val).expect("task must produce stream");
    stream.next().await.expect("task stream must yield action")
}

async fn drive_output(task_val: iced::Task<Message>) -> Message {
    match drive_single_task(task_val).await {
        Action::Output(msg) => msg,
        other => panic!("expected Action::Output, got {other:?}"),
    }
}

fn dummy_account() -> AccountSummary {
    AccountSummary {
        account_id: AccountId::new_v7(),
        display_name: String::from("Personal"),
        provider_kind: ProviderKind::ICloud,
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("user"),
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("user@icloud.com"),
        auto_saves_sent: true,
        envelope_from_mode: EnvelopeFromMode::SenderIdentity,
        sync_interval: SyncInterval::Minutes5,
        notifications_enabled: true,
        sender_identities: Vec::new(),
    }
}
