use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Barrier, Notify};

use super::{StubImap, StubSmtp};
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{AccountId, AddAccountRequest, ProviderKind, TlsMode};
use crate::error::CoreError;
use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use crate::service::{CoreHandle, RefreshSignal, SetupProtocol};
use crate::storage_paths::AppPaths;

struct BarrierImap {
    barrier: Arc<Barrier>,
    calls: AtomicUsize,
}

impl ImapBackend for BarrierImap {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let barrier = Arc::clone(&self.barrier);
        Box::pin(async move {
            barrier.wait().await;
            Ok(())
        })
    }
}

struct BarrierSmtp {
    barrier: Arc<Barrier>,
    calls: AtomicUsize,
}

impl SmtpBackend for BarrierSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let barrier = Arc::clone(&self.barrier);
        Box::pin(async move {
            barrier.wait().await;
            Ok(())
        })
    }
}

/// SMTP probe that reports entry and then waits for an explicit release.
struct GatedSmtp {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    calls: AtomicUsize,
}

impl SmtpBackend for GatedSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(())
        })
    }
}

fn custom_request(imap_password: &str, smtp_password: &str) -> AddAccountRequest {
    AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from("M41 Work"),
        from_email: String::from("hello@m41domain.example"),
        imap_host: String::from("imap.m41domain.example"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("hello@m41domain.example"),
        imap_password: SecretString::new(imap_password),
        smtp_host: String::from("smtp.m41domain.example"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("hello@m41domain.example"),
        smtp_password: SecretString::new(smtp_password),
    }
}

async fn boot(
    label: &str,
    imap: Arc<dyn ImapBackend>,
    smtp: Arc<dyn SmtpBackend>,
) -> (
    std::path::PathBuf,
    Arc<InMemoryCredentialStore>,
    Arc<CoreHandle>,
) {
    let root = std::env::temp_dir().join(format!("m41l-setup-{label}-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let core = Arc::new(
        CoreHandle::boot_with_ports(paths, creds.clone(), imap, smtp)
            .await
            .expect("boot"),
    );
    (root, creds, core)
}

#[tokio::test]
async fn validation_precedes_network_and_writes_nothing() {
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());
    let (root, creds, core) = boot("validate", imap.clone(), smtp.clone()).await;
    let mut refresh_rx = core.subscribe_refresh();

    let mut req = custom_request("imap-secret", "smtp-secret");
    req.imap_port = 0;
    for protocol in [SetupProtocol::Imap, SetupProtocol::Smtp] {
        let err = core
            .test_account_setup(&req, protocol)
            .await
            .expect_err("invalid request must fail validation");
        assert_eq!(err, CoreError::Validation("Invalid IMAP port"));
    }

    assert!(imap.calls().is_empty());
    assert!(smtp.calls().is_empty());
    assert!(creds.is_empty());
    assert!(core.snapshot().await.expect("snap").accounts.is_empty());
    assert!(matches!(
        refresh_rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn probes_only_requested_protocol_and_writes_nothing_on_success() {
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());
    let (root, creds, core) = boot("isolated", imap.clone(), smtp.clone()).await;
    let mut refresh_rx = core.subscribe_refresh();
    let req = custom_request("imap-secret", "smtp-secret");

    core.test_account_setup(&req, SetupProtocol::Imap)
        .await
        .expect("imap probe");
    assert_eq!(imap.calls().len(), 1);
    assert!(smtp.calls().is_empty());

    core.test_account_setup(&req, SetupProtocol::Smtp)
        .await
        .expect("smtp probe");
    assert_eq!(imap.calls().len(), 1);
    assert_eq!(smtp.calls().len(), 1);

    assert!(creds.is_empty(), "probes must never write keyring slots");
    assert!(core.snapshot().await.expect("snap").accounts.is_empty());
    assert!(matches!(
        refresh_rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn accepts_both_protocols_concurrently() {
    // Both probes must enter the verifier before either can finish.
    let barrier = Arc::new(Barrier::new(2));
    let imap = Arc::new(BarrierImap {
        barrier: Arc::clone(&barrier),
        calls: AtomicUsize::new(0),
    });
    let smtp = Arc::new(BarrierSmtp {
        barrier: Arc::clone(&barrier),
        calls: AtomicUsize::new(0),
    });
    let (root, _creds, core) = boot("parallel", imap.clone(), smtp.clone()).await;
    let req = custom_request("imap-secret", "smtp-secret");

    let (imap_res, smtp_res) = tokio::join!(
        core.test_account_setup(&req, SetupProtocol::Imap),
        core.test_account_setup(&req, SetupProtocol::Smtp)
    );
    assert!(imap_res.is_ok());
    assert!(smtp_res.is_ok());
    assert_eq!(imap.calls.load(Ordering::SeqCst), 1);
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn imap_failure_does_not_short_circuit_smtp() {
    let imap = Arc::new(StubImap::err(CoreError::AuthRejected {
        host: String::from("imap.m41domain.example"),
        port: 993,
    }));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let smtp = Arc::new(GatedSmtp {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        calls: AtomicUsize::new(0),
    });
    let (root, _creds, core) = boot("no-short-circuit", imap, smtp.clone()).await;
    let req = custom_request("imap-secret", "smtp-secret");

    let smtp_task = tokio::spawn({
        let core = Arc::clone(&core);
        let req = req.clone();
        async move { core.test_account_setup(&req, SetupProtocol::Smtp).await }
    });

    let imap_err = core
        .test_account_setup(&req, SetupProtocol::Imap)
        .await
        .expect_err("imap probe rejects");
    assert!(matches!(imap_err, CoreError::AuthRejected { .. }));

    entered.notified().await;
    release.notify_waiters();
    assert!(smtp_task.await.expect("smtp task").is_ok());
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn each_protocol_receives_only_its_resolved_password() {
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());
    let (root, _creds, core) = boot("distinct-probe", imap.clone(), smtp.clone()).await;
    let req = custom_request("imap-secret", "smtp-secret");

    core.test_account_setup(&req, SetupProtocol::Imap)
        .await
        .expect("imap probe");
    core.test_account_setup(&req, SetupProtocol::Smtp)
        .await
        .expect("smtp probe");

    let imap_calls = imap.calls();
    let smtp_calls = smtp.calls();
    assert_eq!(imap_calls.len(), 1);
    assert_eq!(smtp_calls.len(), 1);
    assert_eq!(imap_calls[0].password.expose_secret(), "imap-secret");
    assert_eq!(smtp_calls[0].password.expose_secret(), "smtp-secret");
    assert_eq!(imap_calls[0].host, "imap.m41domain.example");
    assert_eq!(smtp_calls[0].host, "smtp.m41domain.example");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn save_stores_distinct_protocol_passwords_in_matching_slots() {
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());
    let (root, creds, core) = boot("distinct-save", imap, smtp).await;

    let summary = core
        .add_account(custom_request("imap-secret", "smtp-secret"))
        .await
        .expect("add account");

    assert_eq!(
        creds
            .get(&summary.account_id, CredentialSlot::ImapPass)
            .expect("imap slot")
            .expose_secret(),
        "imap-secret"
    );
    assert_eq!(
        creds
            .get(&summary.account_id, CredentialSlot::SmtpPass)
            .expect("smtp slot")
            .expose_secret(),
        "smtp-secret"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn save_emits_one_snapshot_refresh_and_one_account() {
    let imap = Arc::new(StubImap::ok());
    let smtp = Arc::new(StubSmtp::ok());
    let (root, _creds, core) = boot("save-shape", imap, smtp).await;
    let mut refresh_rx = core.subscribe_refresh();

    let summary = core
        .add_account(custom_request("imap-secret", "smtp-secret"))
        .await
        .expect("add account");
    assert_eq!(
        refresh_rx.recv().await.expect("refresh"),
        RefreshSignal::SnapshotChanged
    );
    assert!(matches!(
        refresh_rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    let snap = core.snapshot().await.expect("snap");
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].account_id, summary.account_id);
    assert_eq!(snap.accounts[0].sender_identities.len(), 1);
    assert!(snap.accounts[0].sender_identities[0].is_default);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
