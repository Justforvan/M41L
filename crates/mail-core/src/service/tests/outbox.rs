//! Story 4.3 outbox: durable submission, EML/blob shape, provider-aware Sent completion, failure
//! classes, and account-removal blob purge.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AddAccountRequest, DraftId, DraftPrefill, MessageId,
    OutboxId, OutboxState, ProviderKind, SaveDraftRequest, StandardFolder, ThreadId, TlsMode,
};
use crate::net::{BoxFuture, ConnectionParams, SmtpBackend, SmtpFailure, SmtpSendRequest};
use crate::service::{CoreHandle, RefreshSignal};
use crate::storage_paths::AppPaths;

use super::StubImap;

struct RecordingSmtp {
    calls: StdMutex<Vec<SmtpSendRequest>>,
    failure: StdMutex<Option<SmtpFailure>>,
    dropped: StdMutex<Vec<AccountId>>,
}

impl RecordingSmtp {
    fn ok() -> Self {
        Self {
            calls: StdMutex::new(Vec::new()),
            failure: StdMutex::new(None),
            dropped: StdMutex::new(Vec::new()),
        }
    }

    fn failing(failure: SmtpFailure) -> Self {
        let smtp = Self::ok();
        *smtp.failure.lock().expect("lock") = Some(failure);
        smtp
    }

    fn calls(&self) -> Vec<SmtpSendRequest> {
        self.calls.lock().expect("lock").clone()
    }

    fn dropped(&self) -> Vec<AccountId> {
        self.dropped.lock().expect("lock").clone()
    }
}

impl SmtpBackend for RecordingSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), crate::error::CoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn send_raw<'a>(&'a self, request: SmtpSendRequest) -> BoxFuture<'a, Result<(), SmtpFailure>> {
        self.calls.lock().expect("lock").push(request);
        let failure = self.failure.lock().expect("lock").clone();
        Box::pin(async move {
            match failure {
                Some(failure) => Err(failure),
                None => Ok(()),
            }
        })
    }

    fn drop_account(&self, account_id: &AccountId) {
        self.dropped.lock().expect("lock").push(account_id.clone());
    }
}

struct GatedSmtp {
    calls: StdMutex<Vec<SmtpSendRequest>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    first_failure: StdMutex<Option<SmtpFailure>>,
}

impl GatedSmtp {
    fn new() -> Self {
        Self {
            calls: StdMutex::new(Vec::new()),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            first_failure: StdMutex::new(None),
        }
    }

    fn failing_then_gated(failure: SmtpFailure) -> Self {
        let smtp = Self::new();
        *smtp.first_failure.lock().expect("lock") = Some(failure);
        smtp
    }

    fn calls(&self) -> Vec<SmtpSendRequest> {
        self.calls.lock().expect("lock").clone()
    }
}

impl SmtpBackend for GatedSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), crate::error::CoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn send_raw<'a>(&'a self, request: SmtpSendRequest) -> BoxFuture<'a, Result<(), SmtpFailure>> {
        self.calls.lock().expect("lock").push(request);
        if let Some(failure) = self.first_failure.lock().expect("lock").take() {
            return Box::pin(async move { Err(failure) });
        }
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(())
        })
    }
}

struct PendingSmtp {
    entered: Arc<Notify>,
}

impl SmtpBackend for PendingSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), crate::error::CoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn send_raw<'a>(&'a self, _request: SmtpSendRequest) -> BoxFuture<'a, Result<(), SmtpFailure>> {
        self.entered.notify_one();
        Box::pin(std::future::pending())
    }
}

struct Ctx {
    root: PathBuf,
    paths: AppPaths,
    creds: Arc<InMemoryCredentialStore>,
    core: Arc<CoreHandle>,
    account_id: AccountId,
}

async fn boot(tag: &str, provider: ProviderKind, smtp: Arc<RecordingSmtp>) -> Ctx {
    boot_with_smtp(tag, provider, smtp).await
}

async fn boot_with_smtp(tag: &str, provider: ProviderKind, smtp: Arc<dyn SmtpBackend>) -> Ctx {
    let root = std::env::temp_dir().join(format!("m41l-outbox-{tag}-{}", uuid::Uuid::new_v4()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let core = Arc::new(
        CoreHandle::boot_with_ports(paths.clone(), creds.clone(), Arc::new(StubImap::ok()), smtp)
            .await
            .expect("boot core"),
    );
    let (imap_host, smtp_host) = match provider {
        ProviderKind::Gmail => ("imap.gmail.com", "smtp.gmail.com"),
        _ => ("imap.example.test", "smtp.example.test"),
    };
    let account = core
        .add_account(AddAccountRequest {
            provider_kind: provider,
            display_name: String::from("Work"),
            from_email: String::from("me@example.com"),
            imap_host: String::from(imap_host),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("me@example.com"),
            imap_password: crate::credentials::SecretString::new("imap-secret"),
            smtp_host: String::from(smtp_host),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("me@example.com"),
            smtp_password: crate::credentials::SecretString::new("smtp-secret"),
        })
        .await
        .expect("add account");
    Ctx {
        root,
        paths,
        creds,
        core,
        account_id: account.account_id,
    }
}

impl Ctx {
    async fn seed_draft(&self, to: &[&str], cc: &[&str], bcc: &[&str]) -> DraftId {
        let draft_id = DraftId::new_v7();
        self.core
            .create_draft(
                draft_id.clone(),
                Some(self.account_id.clone()),
                DraftPrefill::Compose,
            )
            .await
            .expect("create draft");
        self.core
            .save_draft(SaveDraftRequest {
                draft_id: draft_id.clone(),
                account_id: self.account_id.clone(),
                sender_identity_id: None,
                to_addrs: to.iter().map(|value| value.to_string()).collect(),
                cc_addrs: cc.iter().map(|value| value.to_string()).collect(),
                bcc_addrs: bcc.iter().map(|value| value.to_string()).collect(),
                subject: String::from("Outbox subject"),
                body_text: String::from("Hello outbox"),
            })
            .await
            .expect("save draft");
        draft_id
    }

    fn send_request(&self, draft_id: DraftId) -> SaveDraftRequest {
        SaveDraftRequest {
            draft_id,
            account_id: self.account_id.clone(),
            sender_identity_id: None,
            to_addrs: vec![String::from("to@example.test")],
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: String::from("Outbox subject"),
            body_text: String::from("Hello outbox"),
        }
    }

    async fn seed_received_thread(&self) -> (ThreadId, MessageId) {
        let thread_id = ThreadId::new_v7();
        let message_id = MessageId::new_v7();
        let acct = self.account_id.as_str().to_owned();
        let tid = thread_id.as_str().to_owned();
        let mid = message_id.as_str().to_owned();
        let guard = self.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_received_thread", move |conn| {
                conn.execute(
                    "INSERT INTO threads (
                        thread_id, account_id, subject, snippet, latest_message_at,
                        latest_message_at_ms, is_unread, is_starred, message_count,
                        created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'Reply subject', '', '2026-12-01T00:00:00Z',
                        1000, 1, 0, 1, 1000, 1000)",
                    rusqlite::params![&tid, &acct],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid,
                        rfc_message_id, in_reply_to, references_json,
                        from_name, from_address, to_json, cc_json,
                        delivered_to, reply_to, subject, snippet,
                        received_at, received_at_ms, size_bytes,
                        is_unread, is_starred, has_attachments, body_state,
                        created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'inbox',
                        'INBOX', 100, 7,
                        'source@example.test', NULL, '[\"root@example.test\"]',
                        'Alice', 'alice@example.test', '[\"me@example.com\"]', '[]',
                        NULL, NULL, 'Reply subject', 'Source snippet',
                        '2026-12-01T00:00:00Z', 1000, 128,
                        1, 0, 0, 'Cached',
                        1000, 1000
                     )",
                    rusqlite::params![&mid, &acct, &tid],
                )?;
                conn.execute(
                    "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                     VALUES (?1, NULL, 'Source body.', 1000)",
                    rusqlite::params![mid],
                )?;
                Ok(())
            })
            .await
            .expect("seed received thread");
        (thread_id, message_id)
    }

    async fn seed_sent_copy(&self, rfc_message_id: &str) {
        self.seed_sent_copy_with_coords(rfc_message_id, Some(9), Some(1))
            .await;
    }

    async fn seed_sent_copy_with_coords(
        &self,
        rfc_message_id: &str,
        uidvalidity: Option<u32>,
        uid: Option<u32>,
    ) {
        let acct = self.account_id.clone();
        let rfc = rfc_message_id.to_owned();
        let guard = self.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("seed_sent_copy", move |conn| {
                let thread_id = ThreadId::new_v7();
                let message_id = MessageId::new_v7();
                conn.execute(
                    "INSERT INTO threads ( \
                        thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, \
                        created_at_ms, updated_at_ms \
                     ) VALUES (?1, ?2, 'Outbox subject', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![thread_id.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, \
                        remote_folder_name, uidvalidity, uid, \
                        rfc_message_id, in_reply_to, references_json, \
                        from_name, from_address, to_json, cc_json, \
                        delivered_to, reply_to, subject, snippet, \
                        received_at, received_at_ms, size_bytes, \
                        is_unread, is_starred, has_attachments, \
                        body_state, bodystructure_json, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, 'sent', \
                        'Sent', ?5, ?6, \
                        ?4, NULL, '[]', \
                        'Me', 'me@example.com', '[\"to@example.test\"]', '[]', \
                        NULL, NULL, 'Outbox subject', '', \
                        '2026-12-01T00:00:00Z', 1000, 10, \
                        0, 0, 0, \
                        'Cached', NULL, 1000, 1000 \
                     )",
                    rusqlite::params![
                        message_id.as_str(),
                        acct.as_str(),
                        thread_id.as_str(),
                        rfc,
                        uidvalidity,
                        uid,
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("seed sent copy");
    }

    fn outbox_dir(&self, outbox_id: &OutboxId) -> PathBuf {
        self.paths.outbox_blob_dir(&self.account_id, outbox_id)
    }

    async fn wait_terminal(&self, outbox_id: &OutboxId) -> Option<OutboxId> {
        for _ in 0..300 {
            let item = {
                let guard = self.core.store.lock().await;
                let store = guard.as_ref().expect("store");
                store
                    .load_outbox_item(outbox_id)
                    .await
                    .expect("load outbox")
            };
            match item {
                Some(item)
                    if matches!(
                        item.state,
                        OutboxState::Failed | OutboxState::Uncertain | OutboxState::Sent
                    ) =>
                {
                    return Some(item.outbox_id);
                }
                None => return None,
                Some(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("outbox item did not reach a terminal state");
    }

    async fn stored_item(&self, outbox_id: &OutboxId) -> Option<crate::domain::OutboxItem> {
        let guard = self.core.store.lock().await;
        let store = guard.as_ref().expect("store");
        store
            .load_outbox_item(outbox_id)
            .await
            .expect("load outbox")
    }

    async fn force_state(
        &self,
        outbox_id: &OutboxId,
        state: &'static str,
        class: Option<&'static str>,
    ) {
        let acct = self.account_id.clone();
        let id = outbox_id.clone();
        let guard = self.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("force_outbox_state", move |conn| {
                conn.execute(
                    "UPDATE outbox_items SET state = ?1, error_class = ?2 WHERE outbox_id = ?3 AND account_id = ?4",
                    rusqlite::params![state, class, id.as_str(), acct.as_str()],
                )?;
                Ok(())
            })
            .await
            .expect("force state");
    }

    async fn wait_dir_gone(path: PathBuf) {
        for _ in 0..200 {
            if !path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("directory was not pruned: {}", path.display());
    }

    async fn finish(self) {
        let _ = self.core.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn send_draft_persists_eml_attachment_and_deletes_the_draft() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("submit", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;

    let attachment_source = ctx.root.join("report.txt");
    std::fs::write(&attachment_source, b"attachment-bytes").expect("write attachment");
    ctx.core
        .add_draft_attachment_from_path(&draft_id, attachment_source)
        .await
        .expect("add attachment");

    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id.clone()))
        .await
        .expect("send draft");

    assert_eq!(item.state, OutboxState::Pending);
    assert!(item.rfc_message_id.contains('@'));
    assert!(
        ctx.paths
            .outbox_eml_exists(&ctx.account_id, &item.outbox_id)
    );
    let eml = ctx
        .paths
        .read_outbox_eml_verified(&ctx.account_id, &item.outbox_id)
        .expect("read eml")
        .expect("eml exists");
    let eml_text = String::from_utf8_lossy(&eml);
    assert!(eml_text.contains("Subject: Outbox subject"));
    assert!(eml_text.contains("To: to@example.test"));
    assert!(eml_text.contains("Content-Type: text/plain"));
    assert!(item.attachments.len() == 1);
    assert!(
        ctx.paths
            .outbox_attachment_path(
                &ctx.account_id,
                &item.outbox_id,
                &item.attachments[0].attachment_id
            )
            .exists()
    );
    assert!(
        ctx.core
            .load_draft(&draft_id)
            .await
            .expect("load draft")
            .is_none(),
        "draft must be deleted with the outbox insert"
    );
    assert!(
        !ctx.paths
            .draft_blob_dir(&ctx.account_id, &draft_id)
            .exists(),
        "draft attachment blobs are swept after the outbox commit"
    );

    assert!(ctx.wait_terminal(&item.outbox_id).await.is_none());
    let rfc_message_id = item.rfc_message_id.clone();
    let acct = ctx.account_id.as_str().to_owned();
    let (message_id, attachment_count, blob_uuid, filename): (String, i64, String, String) = ctx
        .core
        .read_pool
        .read("check_local_sent_attachment", move |conn| {
            let (message_id, count): (String, i64) = conn.query_row(
                "SELECT m.message_id, COUNT(a.attachment_id) \
                     FROM messages m JOIN attachments a ON a.message_id = m.message_id \
                     WHERE m.account_id = ?1 AND m.rfc_message_id = ?2",
                rusqlite::params![acct, rfc_message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let (blob_uuid, filename): (String, String) = conn.query_row(
                "SELECT blob_uuid, filename FROM attachments WHERE message_id = ?1",
                rusqlite::params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((message_id, count, blob_uuid, filename))
        })
        .await
        .expect("query local sent attachment");
    assert_eq!(attachment_count, 1);
    assert_eq!(filename, "report.txt");
    let message_id = crate::domain::MessageId::parse(&message_id).expect("message id");
    assert!(
        ctx.paths
            .blob_path(&ctx.account_id, &message_id, &blob_uuid)
            .exists(),
        "local Sent attachment bytes are copied into message blobs"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn send_draft_invalid_recipients_preserve_the_draft_and_write_no_blobs() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("invalid", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;

    let mut invalid_to = ctx.send_request(draft_id.clone());
    invalid_to.to_addrs = vec![String::from("not-an-address")];
    assert_eq!(
        ctx.core
            .send_draft(invalid_to)
            .await
            .expect_err("invalid to"),
        crate::error::CoreError::Validation("Invalid To")
    );

    let mut invalid_cc = ctx.send_request(draft_id.clone());
    invalid_cc.cc_addrs = vec![String::from("bad")];
    assert_eq!(
        ctx.core
            .send_draft(invalid_cc)
            .await
            .expect_err("invalid cc"),
        crate::error::CoreError::Validation("Invalid Cc")
    );

    let mut invalid_bcc = ctx.send_request(draft_id.clone());
    invalid_bcc.bcc_addrs = vec![String::from("bad")];
    assert_eq!(
        ctx.core
            .send_draft(invalid_bcc)
            .await
            .expect_err("invalid bcc"),
        crate::error::CoreError::Validation("Invalid Bcc")
    );

    let mut no_recipients = ctx.send_request(draft_id.clone());
    no_recipients.to_addrs.clear();
    assert_eq!(
        ctx.core
            .send_draft(no_recipients)
            .await
            .expect_err("no recipients"),
        crate::error::CoreError::Validation("Invalid To")
    );

    assert!(
        ctx.core
            .load_draft(&draft_id)
            .await
            .expect("load")
            .is_some()
    );
    assert!(
        !ctx.paths
            .outbox_blobs_dir()
            .join(ctx.account_id.as_str())
            .exists(),
        "invalid sends must not create outbox blobs"
    );
    assert!(smtp.calls().is_empty());

    ctx.finish().await;
}

#[tokio::test]
async fn missing_draft_attachment_preserves_the_draft_without_an_outbox_row() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot(
        "missing-attachment",
        ProviderKind::Custom,
        Arc::clone(&smtp),
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;

    let source = ctx.root.join("gone.pdf");
    std::fs::write(&source, b"pdf-bytes").expect("write source");
    let attachment = ctx
        .core
        .add_draft_attachment_from_path(&draft_id, source)
        .await
        .expect("add attachment");
    std::fs::remove_file(ctx.paths.draft_blob_path(
        &ctx.account_id,
        &draft_id,
        &attachment.attachment_id,
    ))
    .expect("remove draft blob");

    assert_eq!(
        ctx.core
            .send_draft(ctx.send_request(draft_id.clone()))
            .await
            .expect_err("missing attachment must fail"),
        crate::error::CoreError::Validation("Attachment unavailable")
    );
    assert!(
        ctx.core
            .load_draft(&draft_id)
            .await
            .expect("load")
            .is_some()
    );
    assert!(
        !ctx.paths
            .outbox_blobs_dir()
            .join(ctx.account_id.as_str())
            .exists()
    );
    assert!(smtp.calls().is_empty());

    ctx.finish().await;
}

#[tokio::test]
async fn bcc_only_reaches_the_smtp_envelope() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("bcc", ProviderKind::Gmail, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&[], &[], &["hidden@example.test"]).await;

    let mut request = ctx.send_request(draft_id);
    request.to_addrs = Vec::new();
    request.bcc_addrs = vec![String::from("hidden@example.test")];
    let item = ctx.core.send_draft(request).await.expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    let calls = smtp.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].recipients,
        vec![String::from("hidden@example.test")]
    );
    let eml = String::from_utf8_lossy(&calls[0].eml).to_ascii_lowercase();
    assert!(!eml.contains("\r\nbcc:"));
    assert!(!eml.contains("\nbcc:"));
    assert!(!eml.contains("to:"));
    assert!(eml.contains(&format!("message-id: <{}>", item.rfc_message_id)));

    ctx.finish().await;
}

#[tokio::test]
async fn auto_saving_provider_inserts_local_sent_and_prunes_the_outbox() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("auto-sent", ProviderKind::Gmail, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");

    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "successful send deletes the outbox row"
    );
    Ctx::wait_dir_gone(ctx.outbox_dir(&item.outbox_id)).await;

    let rfc_message_id = item.rfc_message_id.clone();
    let acct = ctx.account_id.as_str().to_owned();
    let (folder, uid, count, ops, body): (String, Option<u32>, i64, i64, String) =
        ctx.core
            .read_pool
            .read("check_local_sent", move |conn| {
                let folder: String = conn.query_row(
                    "SELECT standard_folder FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2",
                    rusqlite::params![acct, rfc_message_id],
                    |row| row.get(0),
                )?;
                let uid: Option<u32> = conn.query_row(
                    "SELECT uid FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2",
                    rusqlite::params![acct, rfc_message_id],
                    |row| row.get(0),
                )?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2",
                    rusqlite::params![acct, rfc_message_id],
                    |row| row.get(0),
                )?;
                let ops: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1 AND op_type = 'append_to_sent'",
                    rusqlite::params![acct],
                    |row| row.get(0),
                )?;
                let body: String = conn.query_row(
                    "SELECT mb.raw_plain FROM message_bodies mb JOIN messages m ON m.message_id = mb.message_id \
                     WHERE m.account_id = ?1 AND m.rfc_message_id = ?2",
                    rusqlite::params![acct, rfc_message_id],
                    |row| row.get(0),
                )?;
                Ok((folder, uid, count, ops, body))
            })
            .await
            .expect("query local sent");
    assert_eq!(folder, StandardFolder::Sent.as_db_str());
    assert!(uid.is_none(), "local Sent starts uid-less");
    assert_eq!(count, 1);
    assert_eq!(ops, 0, "auto-saving providers never enqueue an append");
    assert!(body.contains("Hello outbox"));

    ctx.finish().await;
}

#[tokio::test]
async fn append_provider_enqueues_durable_append_and_keeps_the_eml() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("append", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");

    assert!(ctx.wait_terminal(&item.outbox_id).await.is_none());
    assert!(
        ctx.paths
            .outbox_eml_exists(&ctx.account_id, &item.outbox_id),
        "append providers keep sent.eml until replay succeeds"
    );

    let acct = ctx.account_id.as_str().to_owned();
    let outbox = item.outbox_id.as_str().to_owned();
    let (ops, stored_outbox): (i64, String) = ctx.core.read_pool
        .read("check_append_op", move |conn| {
            let ops: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1 AND op_type = 'append_to_sent'",
                rusqlite::params![acct],
                |row| row.get(0),
            )?;
            let stored: String = conn.query_row(
                "SELECT outbox_id FROM pending_ops WHERE account_id = ?1 AND op_type = 'append_to_sent'",
                rusqlite::params![acct],
                |row| row.get(0),
            )?;
            Ok((ops, stored))
        })
        .await
        .expect("query append op");
    assert_eq!(ops, 1);
    assert_eq!(stored_outbox, outbox);

    let referenced = {
        let guard = ctx.core.store.lock().await;
        let store = guard.as_ref().expect("store");
        store
            .list_referenced_outbox_blobs()
            .await
            .expect("referenced outbox blobs")
    };
    assert!(
        referenced.contains(&(
            ctx.account_id.as_str().to_owned(),
            item.outbox_id.as_str().to_owned()
        )),
        "pending append ops keep their outbox snapshot referenced"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn smtp_rejection_marks_failed_with_code_and_class() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("reject", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");

    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let failed = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(failed.state, OutboxState::Failed);
    assert_eq!(failed.error_code, Some(550));
    assert_eq!(
        failed.error_class.as_deref(),
        Some("smtp_permanent_rejected")
    );

    let acct = ctx.account_id.as_str().to_owned();
    let sent: i64 = ctx
        .core
        .read_pool
        .read("check_no_sent", move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND standard_folder = 'sent'",
                rusqlite::params![acct],
                |row| row.get(0),
            )
        })
        .await
        .expect("query sent");
    assert_eq!(sent, 0);

    ctx.finish().await;
}

#[tokio::test]
async fn ambiguous_timeout_marks_uncertain() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: None,
        class: "smtp_timeout",
        delivery_unknown: true,
    }));
    let ctx = boot("uncertain", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");

    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let uncertain = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(uncertain.state, OutboxState::Uncertain);
    assert_eq!(uncertain.error_code, None);
    assert_eq!(uncertain.error_class.as_deref(), Some("smtp_timeout"));

    ctx.finish().await;
}

#[tokio::test]
async fn local_persist_failure_after_delivery_marks_uncertain() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "local-persist",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let attachment_source = ctx.root.join("report.txt");
    std::fs::write(&attachment_source, b"attachment-bytes").expect("write attachment");
    ctx.core
        .add_draft_attachment_from_path(&draft_id, attachment_source)
        .await
        .expect("add attachment");

    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    smtp.entered.notified().await;
    let attachment_path = ctx.paths.outbox_attachment_path(
        &ctx.account_id,
        &item.outbox_id,
        &item.attachments[0].attachment_id,
    );
    std::fs::remove_file(&attachment_path).expect("remove attachment snapshot");
    smtp.release.notify_one();

    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let failed = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(failed.state, OutboxState::Uncertain);
    assert_eq!(failed.error_code, None);
    assert_eq!(failed.error_class.as_deref(), Some("local_persist_failed"));

    ctx.finish().await;
}

#[tokio::test]
async fn unknown_requested_sender_identity_fails_without_sending() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("stale-identity", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let mut request = ctx.send_request(draft_id.clone());
    request.sender_identity_id = Some(crate::domain::SenderIdentityId::new_v7());

    let err = ctx
        .core
        .send_draft(request)
        .await
        .expect_err("stale sender identity");
    assert!(matches!(
        err,
        crate::error::CoreError::Validation("Sender identity not found")
    ));
    assert!(smtp.calls().is_empty());

    let acct = ctx.account_id.as_str().to_owned();
    let did = draft_id.as_str().to_owned();
    let remaining: i64 = ctx
        .core
        .read_pool
        .read("stale_identity_draft", move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM local_drafts WHERE draft_id = ?1 AND account_id = ?2",
                rusqlite::params![did, acct],
                |row| row.get(0),
            )
        })
        .await
        .expect("count draft");
    assert_eq!(remaining, 1);

    ctx.finish().await;
}

#[tokio::test]
async fn sync_sent_before_local_completion_does_not_duplicate() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "sent-race",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let attachment_source = ctx.root.join("sent-race-attachment.txt");
    std::fs::write(&attachment_source, b"race-attachment").expect("write attachment");
    ctx.core
        .add_draft_attachment_from_path(&draft_id, attachment_source)
        .await
        .expect("add attachment");
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    smtp.entered.notified().await;

    {
        let guard = ctx.core.store.lock().await;
        let store = guard.as_ref().expect("store");
        let acct = ctx.account_id.clone();
        let rfc = item.rfc_message_id.clone();
        store
            .write_immediate("seed_remote_sent", move |conn| {
                let thread_id = crate::domain::ThreadId::new_v7();
                let message_id = crate::domain::MessageId::new_v7();
                conn.execute(
                    "INSERT INTO threads ( \
                        thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, \
                        created_at_ms, updated_at_ms \
                     ) VALUES (?1, ?2, 'Outbox subject', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![thread_id.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, \
                        remote_folder_name, uidvalidity, uid, \
                        rfc_message_id, in_reply_to, references_json, \
                        from_name, from_address, to_json, cc_json, \
                        delivered_to, reply_to, subject, snippet, \
                        received_at, received_at_ms, size_bytes, \
                        is_unread, is_starred, has_attachments, \
                        body_state, bodystructure_json, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, 'sent', \
                        'Sent', 9, 1, \
                        ?4, NULL, '[]', \
                        'Me', 'me@example.com', '[\"to@example.test\"]', '[]', \
                        NULL, NULL, 'Outbox subject', '', \
                        '2026-12-01T00:00:00Z', 1000, 10, \
                        0, 0, 0, \
                        'Cached', NULL, 1000, 1000 \
                     )",
                    rusqlite::params![
                        message_id.as_str(),
                        acct.as_str(),
                        thread_id.as_str(),
                        rfc,
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("seed remote sent");
    }

    smtp.release.notify_one();
    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "outbox row is deleted after adopting the synced Sent copy"
    );

    let acct = ctx.account_id.as_str().to_owned();
    let rfc = item.rfc_message_id.clone();
    let (sent_count, append_count): (i64, i64) = ctx
        .core
        .read_pool
        .read("sent_race_counts", move |conn| {
            let sent = conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2",
                rusqlite::params![acct, rfc],
                |row| row.get(0),
            )?;
            let appends = conn.query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1 AND op_type = 'append_to_sent'",
                rusqlite::params![acct],
                |row| row.get(0),
            )?;
            Ok((sent, appends))
        })
        .await
        .expect("count sent and appends");
    assert_eq!(sent_count, 1, "the synced Sent row is not duplicated");
    assert_eq!(
        append_count, 0,
        "no append is enqueued for an existing Sent copy"
    );
    Ctx::wait_dir_gone(ctx.paths.outbox_blob_dir(&ctx.account_id, &item.outbox_id)).await;
    let blob_root = ctx.paths.blobs_dir().join(ctx.account_id.as_str());
    let leftovers: Vec<_> = std::fs::read_dir(&blob_root)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "no orphan message attachment blobs after the synced Sent copy wins: {leftovers:?}"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn connection_edit_drops_the_pooled_transport() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("drop-pool", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let guard = ctx
        .core
        .read_pool
        .read("load_summary", {
            let acct = ctx.account_id.clone();
            move |conn| crate::store::load_account_summary_sync(conn, &acct)
        })
        .await
        .expect("summary")
        .expect("account");
    ctx.core
        .update_account_connection(crate::domain::UpdateAccountConnectionRequest {
            account_id: ctx.account_id.clone(),
            provider_kind: guard.provider_kind,
            display_name: guard.display_name,
            imap_host: guard.imap_host,
            imap_port: guard.imap_port,
            imap_tls_mode: guard.imap_tls_mode,
            imap_username: guard.imap_username,
            imap_password: None,
            smtp_host: guard.smtp_host,
            smtp_port: guard.smtp_port,
            smtp_tls_mode: guard.smtp_tls_mode,
            smtp_username: guard.smtp_username,
            smtp_password: None,
        })
        .await
        .expect("update connection");
    assert!(smtp.dropped().contains(&ctx.account_id));

    ctx.finish().await;
}

#[tokio::test]
async fn account_removal_counts_and_purges_non_sent_outbox_items() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(451),
        class: "smtp_transient_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("removal", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    assert!(
        ctx.paths
            .outbox_eml_exists(&ctx.account_id, &item.outbox_id)
    );

    let inspection = ctx
        .core
        .inspect_account_removal(&ctx.account_id)
        .await
        .expect("inspect");
    assert_eq!(inspection.pending_outbox_count, 1);

    ctx.core
        .confirm_remove_account(&ctx.account_id)
        .await
        .expect("remove account");
    assert!(smtp.dropped().contains(&ctx.account_id));
    assert!(
        !ctx.paths
            .outbox_blobs_dir()
            .join(ctx.account_id.as_str())
            .exists(),
        "account removal purges outbox blobs"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn reply_and_quick_reply_sends_reuse_thread_and_store_reply_headers() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("reply-headers", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let (thread_id, source_message_id) = ctx.seed_received_thread().await;

    let reply = ctx
        .core
        .create_draft(
            DraftId::new_v7(),
            Some(ctx.account_id.clone()),
            DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: Some(source_message_id),
            },
        )
        .await
        .expect("reply draft");
    assert_eq!(reply.thread_id, Some(thread_id.clone()));
    assert_eq!(reply.in_reply_to.as_deref(), Some("source@example.test"));

    let item = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: reply.draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: None,
            to_addrs: reply.to_addrs.clone(),
            cc_addrs: reply.cc_addrs.clone(),
            bcc_addrs: reply.bcc_addrs.clone(),
            subject: reply.subject.clone(),
            body_text: String::from("Reply body"),
        })
        .await
        .expect("send reply");
    ctx.wait_terminal(&item.outbox_id).await;

    let rfc_message_id = item.rfc_message_id.clone();
    let acct = ctx.account_id.as_str().to_owned();
    let (thread, in_reply_to, references): (String, Option<String>, String) = ctx
        .core
        .read_pool
        .read("check_reply_sent_headers", move |conn| {
            conn.query_row(
                "SELECT thread_id, in_reply_to, references_json FROM messages \
                 WHERE account_id = ?1 AND rfc_message_id = ?2",
                rusqlite::params![acct, rfc_message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .await
        .expect("reply sent row");
    assert_eq!(thread, thread_id.as_str());
    assert_eq!(in_reply_to.as_deref(), Some("source@example.test"));
    let references: Vec<String> = serde_json::from_str(&references).expect("references json");
    assert!(references.iter().any(|id| id == "root@example.test"));
    assert!(references.iter().any(|id| id == "source@example.test"));

    let reply_eml = String::from_utf8_lossy(&smtp.calls()[0].eml).to_ascii_lowercase();
    assert!(
        reply_eml.contains("in-reply-to: <source@example.test>"),
        "{reply_eml}"
    );
    assert!(
        reply_eml.contains("references: <root@example.test> <source@example.test>"),
        "{reply_eml}"
    );

    let quick = ctx
        .core
        .get_or_create_quick_reply_draft(DraftId::new_v7(), thread_id.clone())
        .await
        .expect("quick reply draft");
    assert_eq!(quick.thread_id, Some(thread_id.clone()));
    assert_eq!(quick.in_reply_to.as_deref(), Some("source@example.test"));

    let quick_item = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: quick.draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: None,
            to_addrs: quick.to_addrs.clone(),
            cc_addrs: quick.cc_addrs.clone(),
            bcc_addrs: quick.bcc_addrs.clone(),
            subject: quick.subject.clone(),
            body_text: String::from("Quick reply body"),
        })
        .await
        .expect("send quick reply");
    ctx.wait_terminal(&quick_item.outbox_id).await;

    let rfc_message_id = quick_item.rfc_message_id.clone();
    let acct = ctx.account_id.as_str().to_owned();
    let (thread, in_reply_to, references): (String, Option<String>, String) = ctx
        .core
        .read_pool
        .read("check_quick_reply_sent_headers", move |conn| {
            conn.query_row(
                "SELECT thread_id, in_reply_to, references_json FROM messages \
                 WHERE account_id = ?1 AND rfc_message_id = ?2",
                rusqlite::params![acct, rfc_message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .await
        .expect("quick reply sent row");
    assert_eq!(thread, thread_id.as_str());
    assert_eq!(in_reply_to.as_deref(), Some("source@example.test"));
    let references: Vec<String> = serde_json::from_str(&references).expect("references json");
    assert!(references.iter().any(|id| id == "source@example.test"));

    ctx.finish().await;
}

#[tokio::test]
async fn smtp_request_uses_non_default_identity_exact_recipients_and_smtp_password() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("request-fields", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let account = ctx
        .core
        .update_account_preferences(
            &ctx.account_id,
            AccountPreferenceUpdate::AddSenderIdentity {
                display_name: String::from("Support"),
                email_address: String::from("support@example.test"),
            },
        )
        .await
        .expect("add sender identity");
    let support = account
        .sender_identities
        .iter()
        .find(|identity| identity.email_address == "support@example.test")
        .expect("support identity")
        .identity_id
        .clone();

    let draft_id = DraftId::new_v7();
    ctx.core
        .create_draft(
            draft_id.clone(),
            Some(ctx.account_id.clone()),
            DraftPrefill::Compose,
        )
        .await
        .expect("create draft");
    let item = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id,
            account_id: ctx.account_id.clone(),
            sender_identity_id: Some(support),
            to_addrs: vec![String::from("to@example.test")],
            cc_addrs: vec![String::from("cc@example.test")],
            bcc_addrs: vec![String::from("bcc@example.test")],
            subject: String::from("Request fields"),
            body_text: String::from("Body"),
        })
        .await
        .expect("send draft");
    ctx.wait_terminal(&item.outbox_id).await;

    let calls = smtp.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].username, "me@example.com");
    assert_eq!(calls[0].password.expose_secret(), "smtp-secret");
    assert_eq!(calls[0].envelope_from, "support@example.test");
    assert_eq!(
        calls[0].recipients,
        vec![
            String::from("to@example.test"),
            String::from("cc@example.test"),
            String::from("bcc@example.test")
        ]
    );
    let eml = String::from_utf8_lossy(&calls[0].eml).to_ascii_lowercase();
    assert!(
        eml.contains("from: support <support@example.test>"),
        "{eml}"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn account_removal_waits_for_in_flight_send_before_deleting_state() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "removal-in-flight",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    smtp.entered.notified().await;

    let core = Arc::clone(&ctx.core);
    let acct = ctx.account_id.clone();
    let remove_task = tokio::spawn(async move { core.confirm_remove_account(&acct).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !remove_task.is_finished(),
        "removal must wait for the in-flight send"
    );
    assert!(
        ctx.core
            .snapshot()
            .await
            .expect("snapshot")
            .accounts
            .iter()
            .any(|account| account.account_id == ctx.account_id)
    );
    assert!(
        ctx.creds
            .get(&ctx.account_id, CredentialSlot::ImapPass)
            .is_ok()
    );
    assert!(
        ctx.paths
            .outbox_eml_exists(&ctx.account_id, &item.outbox_id)
    );

    smtp.release.notify_one();
    remove_task
        .await
        .expect("join removal")
        .expect("remove account");

    assert!(
        !ctx.core
            .snapshot()
            .await
            .expect("snapshot")
            .accounts
            .iter()
            .any(|account| account.account_id == ctx.account_id)
    );
    assert!(
        ctx.creds
            .get(&ctx.account_id, CredentialSlot::ImapPass)
            .is_err()
    );
    assert!(
        !ctx.paths
            .outbox_blobs_dir()
            .join(ctx.account_id.as_str())
            .exists()
    );
    assert_eq!(smtp.calls().len(), 1);

    ctx.finish().await;
}

#[tokio::test]
async fn failed_account_delete_resumes_pending_outbox_delivery() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "resume-pending",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    ctx.core
        .outbox_supervisor
        .stop_and_join_account(&ctx.account_id)
        .await;

    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    let pending = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(pending.state, OutboxState::Pending);
    assert!(smtp.calls().is_empty());

    {
        let conn = rusqlite::Connection::open(ctx.paths.db_path()).expect("open db");
        conn.execute_batch(
            "CREATE TRIGGER fail_account_delete BEFORE DELETE ON accounts
             BEGIN
                 SELECT RAISE(ABORT, 'simulated delete failure');
             END;",
        )
        .expect("install trigger");
    }

    ctx.core
        .confirm_remove_account(&ctx.account_id)
        .await
        .expect_err("delete must fail");
    smtp.entered.notified().await;
    smtp.release.notify_one();
    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "resumed delivery completes and deletes the outbox row"
    );
    assert_eq!(smtp.calls().len(), 1);
    assert!(
        ctx.core
            .snapshot()
            .await
            .expect("snapshot")
            .accounts
            .iter()
            .any(|account| account.account_id == ctx.account_id)
    );
    assert!(
        ctx.creds
            .get(&ctx.account_id, CredentialSlot::SmtpPass)
            .is_ok()
    );

    ctx.finish().await;
}

#[tokio::test]
async fn boot_recovery_maps_stranded_pending_and_sending_rows() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(451),
        class: "smtp_transient_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("boot-recovery", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let pending_draft = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let pending_item = ctx
        .core
        .send_draft(ctx.send_request(pending_draft))
        .await
        .expect("send pending");
    ctx.wait_terminal(&pending_item.outbox_id).await;
    let sending_draft = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let sending_item = ctx
        .core
        .send_draft(ctx.send_request(sending_draft))
        .await
        .expect("send sending");
    ctx.wait_terminal(&sending_item.outbox_id).await;
    ctx.force_state(&pending_item.outbox_id, "pending", None)
        .await;
    ctx.force_state(&sending_item.outbox_id, "sending", None)
        .await;

    let paths = ctx.paths.clone();
    let creds = ctx.creds.clone();
    let root = ctx.root.clone();
    ctx.core.shutdown().await.expect("shutdown");

    let recovered = Arc::new(
        CoreHandle::boot_with_ports(
            paths,
            creds,
            Arc::new(StubImap::ok()),
            Arc::new(RecordingSmtp::ok()),
        )
        .await
        .expect("reboot core"),
    );
    let snapshot = recovered.snapshot().await.expect("snapshot");
    let pending = snapshot
        .outbox_items
        .iter()
        .find(|item| item.outbox_id == pending_item.outbox_id)
        .expect("recovered pending row");
    assert_eq!(pending.state, OutboxState::Failed);
    assert_eq!(
        pending.error_class.as_deref(),
        Some("outbox_interrupted_before_send")
    );
    let sending = snapshot
        .outbox_items
        .iter()
        .find(|item| item.outbox_id == sending_item.outbox_id)
        .expect("recovered sending row");
    assert_eq!(sending.state, OutboxState::Uncertain);
    assert_eq!(
        sending.error_class.as_deref(),
        Some("outbox_interrupted_during_send")
    );
    assert_eq!(
        snapshot.outbox_items.first().map(|item| &item.outbox_id),
        Some(&pending_item.outbox_id),
        "snapshot keeps oldest-first order"
    );

    recovered.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn connect_level_network_failure_is_failed_not_uncertain() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: None,
        class: "smtp_network",
        delivery_unknown: false,
    }));
    let ctx = boot("connect-failed", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let failed = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(failed.state, OutboxState::Failed);
    assert_eq!(failed.error_class.as_deref(), Some("smtp_network"));
    assert_eq!(failed.error_code, None);

    ctx.finish().await;
}

#[tokio::test]
async fn manual_retry_reuses_the_stored_eml_and_message_id_once() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("retry-reuse", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let stored = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(stored.state, OutboxState::Failed);
    let stored_eml = ctx
        .paths
        .read_outbox_eml_verified(&ctx.account_id, &item.outbox_id)
        .expect("read eml")
        .expect("eml exists");

    *smtp.failure.lock().expect("lock") = None;
    ctx.core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect("retry");
    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "successful retry deletes the outbox row"
    );

    let calls = smtp.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].eml, stored_eml, "initial send uses the stored EML");
    assert_eq!(calls[0].eml, calls[1].eml, "retry reuses the stored EML");
    let retry_eml = String::from_utf8_lossy(&calls[1].eml);
    assert!(retry_eml.contains(&format!("Message-ID: <{}>", item.rfc_message_id)));

    let acct = ctx.account_id.as_str().to_owned();
    let rfc = item.rfc_message_id.clone();
    let sent: i64 = ctx
        .core
        .read_pool
        .read("retry_sent_count", move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2 AND standard_folder = 'sent'",
                rusqlite::params![acct, rfc],
                |row| row.get(0),
            )
        })
        .await
        .expect("count sent");
    assert_eq!(sent, 1);

    ctx.finish().await;
}

#[tokio::test]
async fn retry_race_is_refused_after_the_first_claim() {
    let smtp = Arc::new(GatedSmtp::failing_then_gated(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot_with_smtp(
        "retry-race",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );

    ctx.core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect("first retry claims the row");
    smtp.entered.notified().await;
    let second = ctx
        .core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect_err("second retry must be refused");
    assert!(matches!(
        second,
        crate::error::CoreError::Validation("Outbox item not retryable")
    ));

    smtp.release.notify_one();
    assert!(ctx.wait_terminal(&item.outbox_id).await.is_none());
    assert_eq!(smtp.calls().len(), 2, "only the initial send and one retry");

    ctx.finish().await;
}

#[tokio::test]
async fn retry_without_a_worker_restores_the_failed_row_and_sends_nothing() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("retry-no-worker", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    ctx.core
        .outbox_supervisor
        .stop_and_join_account(&ctx.account_id)
        .await;

    ctx.core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect("retry restores instead of failing");
    let restored = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(restored.state, OutboxState::Failed);
    assert_eq!(
        restored.error_class.as_deref(),
        Some("smtp_permanent_rejected")
    );
    assert_eq!(smtp.calls().len(), 1, "no send runs without a worker");

    ctx.finish().await;
}

#[tokio::test]
async fn resume_account_recovers_rows_stranded_by_a_stopped_worker() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("resume-stranded", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;
    ctx.force_state(&item.outbox_id, "sending", None).await;
    ctx.core
        .outbox_supervisor
        .stop_and_join_account(&ctx.account_id)
        .await;

    ctx.core
        .outbox_supervisor
        .resume_account(&ctx.account_id)
        .await;
    let recovered = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(recovered.state, OutboxState::Uncertain);
    assert_eq!(
        recovered.error_class.as_deref(),
        Some("outbox_interrupted_during_send")
    );

    ctx.finish().await;
}

#[tokio::test]
async fn edit_outbox_item_restores_body_headers_and_attachments_as_a_new_draft() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("edit-draft", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let attachment_source = ctx.root.join("edit.txt");
    std::fs::write(&attachment_source, b"edit-attachment").expect("write attachment");
    ctx.core
        .add_draft_attachment_from_path(&draft_id, attachment_source)
        .await
        .expect("add attachment");
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;
    let old_rfc_message_id = item.rfc_message_id.clone();

    let edit = ctx
        .core
        .edit_outbox_item(&item.outbox_id)
        .await
        .expect("edit to draft");
    assert_eq!(edit.account_id, ctx.account_id);
    assert_eq!(edit.subject, "Outbox subject");
    assert_eq!(edit.to_addrs, vec![String::from("to@example.test")]);
    assert!(
        edit.body_text.contains("Hello outbox"),
        "{:?}",
        edit.body_text
    );
    assert_eq!(edit.attachments.len(), 1);
    assert!(
        ctx.paths.draft_blob_exists(
            &ctx.account_id,
            &edit.draft_id,
            &edit.attachments[0].attachment_id
        ),
        "attachment snapshot is copied into draft blobs"
    );
    assert!(
        ctx.stored_item(&item.outbox_id).await.is_none(),
        "edit deletes the outbox row"
    );
    Ctx::wait_dir_gone(ctx.outbox_dir(&item.outbox_id)).await;

    *smtp.failure.lock().expect("lock") = None;
    let resent = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: edit.draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: edit.sender_identity_id.clone(),
            to_addrs: edit.to_addrs.clone(),
            cc_addrs: edit.cc_addrs.clone(),
            bcc_addrs: edit.bcc_addrs.clone(),
            subject: edit.subject.clone(),
            body_text: edit.body_text.clone(),
        })
        .await
        .expect("resubmit edited draft");
    assert_ne!(resent.rfc_message_id, old_rfc_message_id);
    ctx.wait_terminal(&resent.outbox_id).await;

    ctx.finish().await;
}

#[tokio::test]
async fn discard_refuses_sending_and_prunes_failed_rows() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "discard-guards",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    smtp.entered.notified().await;

    let refused = ctx
        .core
        .discard_outbox_item(&item.outbox_id)
        .await
        .expect_err("sending rows cannot be discarded");
    assert!(matches!(
        refused,
        crate::error::CoreError::Validation("Outbox item not discardable")
    ));

    smtp.release.notify_one();
    assert!(ctx.wait_terminal(&item.outbox_id).await.is_none());

    let failed_smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let failed_ctx = boot("discard-failed", ProviderKind::Custom, failed_smtp).await;
    let failed_draft = failed_ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let failed = failed_ctx
        .core
        .send_draft(failed_ctx.send_request(failed_draft))
        .await
        .expect("send failed");
    failed_ctx.wait_terminal(&failed.outbox_id).await;
    failed_ctx
        .core
        .discard_outbox_item(&failed.outbox_id)
        .await
        .expect("discard failed row");
    assert!(failed_ctx.stored_item(&failed.outbox_id).await.is_none());
    Ctx::wait_dir_gone(failed_ctx.outbox_dir(&failed.outbox_id)).await;

    ctx.finish().await;
    failed_ctx.finish().await;
}

#[tokio::test]
async fn sent_sync_ingest_reconciles_an_uncertain_outbox_row() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: None,
        class: "smtp_timeout",
        delivery_unknown: true,
    }));
    let ctx = boot("sent-reconcile", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;
    ctx.force_state(&item.outbox_id, "uncertain", Some("smtp_timeout"))
        .await;

    let parsed = crate::sync::ingest::ParsedMessage {
        message_id: crate::domain::MessageId::new_v7(),
        standard_folder: StandardFolder::Sent,
        remote_folder_name: String::from("Sent"),
        uidvalidity: 9,
        uid: 42,
        rfc_message_id: Some(item.rfc_message_id.clone()),
        in_reply_to: None,
        references: Vec::new(),
        from_name: String::from("Me"),
        from_address: String::from("me@example.com"),
        to_addresses: vec![String::from("to@example.test")],
        cc_addresses: Vec::new(),
        delivered_to: None,
        reply_to: None,
        subject: String::from("Outbox subject"),
        snippet: String::from("Hello outbox"),
        received_at: String::from("2026-12-06T00:00:00Z"),
        received_at_ms: 1_000,
        size_bytes: 10,
        is_unread: false,
        is_starred: false,
        has_attachments: false,
        body_state: crate::sync::ingest::BodyState::Cached,
        bodystructure_json: None,
        raw_html: None,
        raw_plain: Some(String::from("Hello outbox")),
        attachments: Vec::new(),
    };
    let outcome = {
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .ingest_parsed_messages(&ctx.account_id, vec![parsed])
            .await
            .expect("ingest sent copy")
    };
    assert_eq!(outcome.reconciled_outbox_ids, vec![item.outbox_id.clone()]);
    assert!(ctx.stored_item(&item.outbox_id).await.is_none());
    let snapshot = ctx.core.snapshot().await.expect("snapshot");
    assert!(
        !snapshot
            .outbox_items
            .iter()
            .any(|row| row.outbox_id == item.outbox_id),
        "banner snapshot no longer carries the reconciled item"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn retry_reconciles_when_the_sent_copy_already_exists() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("retry-reconcile", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    ctx.seed_sent_copy(&item.rfc_message_id).await;
    *smtp.failure.lock().expect("lock") = Some(SmtpFailure {
        code: None,
        class: "smtp_timeout",
        delivery_unknown: true,
    });

    ctx.core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect("retry");
    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "the worker deletes the row instead of leaving it uncertain"
    );
    Ctx::wait_dir_gone(ctx.outbox_dir(&item.outbox_id)).await;

    ctx.finish().await;
}

#[tokio::test]
async fn reingesting_an_existing_sent_copy_reconciles_an_uncertain_outbox_row() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot(
        "reingest-reconcile",
        ProviderKind::Custom,
        Arc::clone(&smtp),
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;
    let parsed = crate::sync::ingest::ParsedMessage {
        message_id: MessageId::new_v7(),
        standard_folder: StandardFolder::Sent,
        remote_folder_name: String::from("Sent"),
        uidvalidity: 9,
        uid: 42,
        rfc_message_id: Some(item.rfc_message_id.clone()),
        in_reply_to: None,
        references: Vec::new(),
        from_name: String::from("Me"),
        from_address: String::from("me@example.com"),
        to_addresses: vec![String::from("to@example.test")],
        cc_addresses: Vec::new(),
        delivered_to: None,
        reply_to: None,
        subject: String::from("Outbox subject"),
        snippet: String::from("Hello outbox"),
        received_at: String::from("2026-12-06T00:00:00Z"),
        received_at_ms: 1_000,
        size_bytes: 10,
        is_unread: false,
        is_starred: false,
        has_attachments: false,
        body_state: crate::sync::ingest::BodyState::Cached,
        bodystructure_json: None,
        raw_html: None,
        raw_plain: Some(String::from("Hello outbox")),
        attachments: Vec::new(),
    };
    let first = {
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .ingest_parsed_messages(&ctx.account_id, vec![parsed.clone()])
            .await
            .expect("first ingest")
    };
    assert!(
        first.reconciled_outbox_ids.is_empty(),
        "a failed row is not reconciled by a Sent copy"
    );
    ctx.force_state(&item.outbox_id, "uncertain", Some("smtp_timeout"))
        .await;

    let second = {
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .ingest_parsed_messages(&ctx.account_id, vec![parsed])
            .await
            .expect("second ingest")
    };
    assert_eq!(second.reconciled_outbox_ids, vec![item.outbox_id.clone()]);
    assert!(ctx.stored_item(&item.outbox_id).await.is_none());

    ctx.finish().await;
}

#[tokio::test]
async fn failed_send_emits_snapshot_changed_for_the_banner() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("failure-refresh", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let mut refresh = ctx.core.subscribe_refresh();
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    let mut saw_snapshot = false;
    for _ in 0..50 {
        match tokio::time::timeout(Duration::from_millis(100), refresh.recv()).await {
            Ok(Ok(RefreshSignal::SnapshotChanged)) => {
                saw_snapshot = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        saw_snapshot,
        "a persisted failure must refresh the outbox banner"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn boot_recovery_deletes_a_sending_row_with_an_existing_sent_copy() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("boot-reconcile", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;
    ctx.force_state(&item.outbox_id, "sending", None).await;

    {
        let guard = ctx.core.store.lock().await;
        let store = guard.as_ref().expect("store");
        let acct = ctx.account_id.clone();
        let rfc = item.rfc_message_id.clone();
        store
            .write_immediate("seed_sent_before_recovery", move |conn| {
                let thread_id = crate::domain::ThreadId::new_v7();
                let message_id = crate::domain::MessageId::new_v7();
                conn.execute(
                    "INSERT INTO threads ( \
                        thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, \
                        created_at_ms, updated_at_ms \
                     ) VALUES (?1, ?2, 'Outbox subject', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![thread_id.as_str(), acct.as_str()],
                )?;
                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, \
                        remote_folder_name, uidvalidity, uid, \
                        rfc_message_id, in_reply_to, references_json, \
                        from_name, from_address, to_json, cc_json, \
                        delivered_to, reply_to, subject, snippet, \
                        received_at, received_at_ms, size_bytes, \
                        is_unread, is_starred, has_attachments, \
                        body_state, bodystructure_json, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, 'sent', \
                        'Sent', 9, 1, \
                        ?4, NULL, '[]', \
                        'Me', 'me@example.com', '[\"to@example.test\"]', '[]', \
                        NULL, NULL, 'Outbox subject', '', \
                        '2026-12-01T00:00:00Z', 1000, 10, \
                        0, 0, 0, \
                        'Cached', NULL, 1000, 1000 \
                     )",
                    rusqlite::params![
                        message_id.as_str(),
                        acct.as_str(),
                        thread_id.as_str(),
                        rfc,
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("seed sent");
    }

    let paths = ctx.paths.clone();
    let creds = ctx.creds.clone();
    let root = ctx.root.clone();
    ctx.core.shutdown().await.expect("shutdown");

    let recovered = Arc::new(
        CoreHandle::boot_with_ports(
            paths,
            creds,
            Arc::new(StubImap::ok()),
            Arc::new(RecordingSmtp::ok()),
        )
        .await
        .expect("reboot core"),
    );
    let snapshot = recovered.snapshot().await.expect("snapshot");
    assert!(
        !snapshot
            .outbox_items
            .iter()
            .any(|row| row.outbox_id == item.outbox_id),
        "a recovered row with a Sent copy is reconciled away"
    );
    assert!(
        !ctx.paths
            .outbox_blob_dir(&ctx.account_id, &item.outbox_id)
            .exists(),
        "boot GC purges the reconciled outbox directory"
    );

    recovered.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn edit_outbox_item_missing_blobs_keeps_the_outbox_row() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("edit-missing-blob", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let source = ctx.root.join("keep.txt");
    std::fs::write(&source, b"keep-me").expect("write attachment");
    ctx.core
        .add_draft_attachment_from_path(&draft_id, source)
        .await
        .expect("add attachment");
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    let attachment_path = ctx.paths.outbox_attachment_path(
        &ctx.account_id,
        &item.outbox_id,
        &item.attachments[0].attachment_id,
    );
    std::fs::remove_file(&attachment_path).expect("remove outbox attachment");
    let err = ctx
        .core
        .edit_outbox_item(&item.outbox_id)
        .await
        .expect_err("missing attachment must fail");
    assert!(matches!(
        err,
        crate::error::CoreError::Validation("Attachment unavailable")
    ));
    assert!(ctx.stored_item(&item.outbox_id).await.is_some());
    assert!(
        ctx.paths
            .outbox_eml_exists(&ctx.account_id, &item.outbox_id)
    );

    let eml_path = ctx.paths.outbox_eml_path(&ctx.account_id, &item.outbox_id);
    std::fs::remove_file(&eml_path).expect("remove outbox eml");
    let err = ctx
        .core
        .edit_outbox_item(&item.outbox_id)
        .await
        .expect_err("missing EML must fail");
    assert!(matches!(
        err,
        crate::error::CoreError::Validation("Outbox content unavailable")
    ));
    assert!(ctx.stored_item(&item.outbox_id).await.is_some());

    ctx.finish().await;
}

#[tokio::test]
async fn local_persist_failed_uncertain_item_requires_edit_or_discard() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot(
        "retry-local-persist",
        ProviderKind::Custom,
        Arc::clone(&smtp),
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    ctx.force_state(&item.outbox_id, "uncertain", Some("local_persist_failed"))
        .await;

    let err = ctx
        .core
        .retry_outbox_item(&item.outbox_id)
        .await
        .expect_err("local persist failure cannot be retried over SMTP");
    assert_eq!(
        err,
        crate::error::CoreError::Validation("Outbox item needs Edit or Discard")
    );
    assert_eq!(smtp.calls().len(), 1, "retry must not reach SMTP");
    let stored = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(stored.state, OutboxState::Uncertain);
    assert_eq!(stored.error_class.as_deref(), Some("local_persist_failed"));

    ctx.finish().await;
}

#[tokio::test]
async fn smtp_envelope_dedupes_the_same_address_across_to_cc_and_bcc() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("envelope-dedupe", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx
        .seed_draft(
            &["Dup@Example.test"],
            &["dup@example.test"],
            &["DUP@EXAMPLE.TEST"],
        )
        .await;

    let item = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: None,
            to_addrs: vec![String::from("Dup@Example.test")],
            cc_addrs: vec![String::from("dup@example.test")],
            bcc_addrs: vec![String::from("DUP@EXAMPLE.TEST")],
            subject: String::from("Outbox subject"),
            body_text: String::from("Hello outbox"),
        })
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    let calls = smtp.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]
            .recipients
            .iter()
            .map(|address| address.to_ascii_lowercase())
            .collect::<Vec<_>>(),
        vec![String::from("dup@example.test")],
        "the envelope carries the duplicate address once"
    );
    assert_eq!(calls[0].recipients.len(), 1);

    ctx.finish().await;
}

#[tokio::test]
async fn resume_recovery_reconciles_sent_copies_and_returns_deleted_ids() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("resume-reconcile", ProviderKind::Custom, Arc::clone(&smtp)).await;

    let delivered_draft = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let delivered = ctx
        .core
        .send_draft(ctx.send_request(delivered_draft))
        .await
        .expect("send delivered");
    ctx.wait_terminal(&delivered.outbox_id).await;
    ctx.force_state(&delivered.outbox_id, "sending", None).await;
    ctx.seed_sent_copy_with_coords(&delivered.rfc_message_id, Some(9), Some(1))
        .await;

    let stranded_draft = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let stranded = ctx
        .core
        .send_draft(ctx.send_request(stranded_draft))
        .await
        .expect("send stranded");
    ctx.wait_terminal(&stranded.outbox_id).await;
    ctx.force_state(&stranded.outbox_id, "sending", None).await;

    let deleted = {
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .recover_stranded_sending_outbox(&ctx.account_id)
            .await
            .expect("recover stranded rows")
    };
    assert_eq!(deleted, vec![delivered.outbox_id.clone()]);
    assert!(ctx.stored_item(&delivered.outbox_id).await.is_none());
    let recovered = ctx
        .stored_item(&stranded.outbox_id)
        .await
        .expect("stranded row");
    assert_eq!(recovered.state, OutboxState::Uncertain);
    assert_eq!(
        recovered.error_class.as_deref(),
        Some("outbox_interrupted_during_send")
    );

    let resumed_draft = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let resumed = ctx
        .core
        .send_draft(ctx.send_request(resumed_draft))
        .await
        .expect("send resumed");
    ctx.wait_terminal(&resumed.outbox_id).await;
    ctx.force_state(&resumed.outbox_id, "sending", None).await;
    ctx.seed_sent_copy_with_coords(&resumed.rfc_message_id, Some(9), Some(2))
        .await;
    let mut refresh = ctx.core.subscribe_refresh();

    ctx.core
        .outbox_supervisor
        .resume_account(&ctx.account_id)
        .await;
    assert!(ctx.stored_item(&resumed.outbox_id).await.is_none());
    Ctx::wait_dir_gone(ctx.outbox_dir(&resumed.outbox_id)).await;
    let mut saw_snapshot = false;
    for _ in 0..20 {
        match tokio::time::timeout(Duration::from_millis(100), refresh.recv()).await {
            Ok(Ok(RefreshSignal::SnapshotChanged)) => {
                saw_snapshot = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        saw_snapshot,
        "resume recovery must refresh the outbox banner"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn shutdown_aborts_a_worker_blocked_in_smtp() {
    let smtp = Arc::new(PendingSmtp {
        entered: Arc::new(Notify::new()),
    });
    let ctx = boot_with_smtp(
        "shutdown-blocked",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    ctx.core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    tokio::time::timeout(Duration::from_secs(5), smtp.entered.notified())
        .await
        .expect("send_raw must be entered");

    tokio::time::timeout(Duration::from_secs(8), ctx.core.shutdown())
        .await
        .expect("shutdown must not hang on a blocked SMTP send")
        .expect("shutdown succeeds");

    let _ = std::fs::remove_dir_all(&ctx.root);
}

#[tokio::test]
async fn sync_sent_copy_without_uid_still_prevents_local_duplicate() {
    let smtp = Arc::new(GatedSmtp::new());
    let ctx = boot_with_smtp(
        "sent-race-uid-null",
        ProviderKind::Custom,
        Arc::clone(&smtp) as Arc<dyn SmtpBackend>,
    )
    .await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    smtp.entered.notified().await;
    ctx.seed_sent_copy_with_coords(&item.rfc_message_id, None, None)
        .await;

    smtp.release.notify_one();
    assert!(
        ctx.wait_terminal(&item.outbox_id).await.is_none(),
        "uid-less Sent copy is adopted instead of duplicated"
    );

    let acct = ctx.account_id.as_str().to_owned();
    let rfc = item.rfc_message_id.clone();
    let (sent_count, append_count): (i64, i64) = ctx
        .core
        .read_pool
        .read("sent_race_uid_null_counts", move |conn| {
            let sent = conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2",
                rusqlite::params![acct, rfc],
                |row| row.get(0),
            )?;
            let appends = conn.query_row(
                "SELECT COUNT(*) FROM pending_ops WHERE account_id = ?1 AND op_type = 'append_to_sent'",
                rusqlite::params![acct],
                |row| row.get(0),
            )?;
            Ok((sent, appends))
        })
        .await
        .expect("count sent and appends");
    assert_eq!(sent_count, 1);
    assert_eq!(append_count, 0);

    ctx.finish().await;
}

#[tokio::test]
async fn edit_to_draft_preserves_reply_headers_and_resent_sent_stays_in_thread() {
    let smtp = Arc::new(RecordingSmtp::failing(SmtpFailure {
        code: Some(550),
        class: "smtp_permanent_rejected",
        delivery_unknown: false,
    }));
    let ctx = boot("edit-reply", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let (thread_id, source_message_id) = ctx.seed_received_thread().await;
    let reply = ctx
        .core
        .create_draft(
            DraftId::new_v7(),
            Some(ctx.account_id.clone()),
            DraftPrefill::Reply {
                thread_id: thread_id.clone(),
                source_message_id: Some(source_message_id),
            },
        )
        .await
        .expect("reply draft");
    let item = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: reply.draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: None,
            to_addrs: reply.to_addrs.clone(),
            cc_addrs: reply.cc_addrs.clone(),
            bcc_addrs: reply.bcc_addrs.clone(),
            subject: reply.subject.clone(),
            body_text: String::from("Reply body"),
        })
        .await
        .expect("send reply");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );

    let edit = ctx
        .core
        .edit_outbox_item(&item.outbox_id)
        .await
        .expect("edit reply to draft");
    assert_eq!(edit.thread_id, Some(thread_id.clone()));
    assert_eq!(edit.in_reply_to.as_deref(), Some("source@example.test"));
    let references = edit
        .references_header
        .as_deref()
        .expect("references header");
    assert!(
        references
            .split_whitespace()
            .any(|id| id == "root@example.test"),
        "{references}"
    );
    assert!(
        references
            .split_whitespace()
            .any(|id| id == "source@example.test"),
        "{references}"
    );

    *smtp.failure.lock().expect("lock") = None;
    let resent = ctx
        .core
        .send_draft(SaveDraftRequest {
            draft_id: edit.draft_id.clone(),
            account_id: ctx.account_id.clone(),
            sender_identity_id: edit.sender_identity_id.clone(),
            to_addrs: edit.to_addrs.clone(),
            cc_addrs: edit.cc_addrs.clone(),
            bcc_addrs: edit.bcc_addrs.clone(),
            subject: edit.subject.clone(),
            body_text: edit.body_text.clone(),
        })
        .await
        .expect("resend edited draft");
    assert!(ctx.wait_terminal(&resent.outbox_id).await.is_none());

    let calls = smtp.calls();
    assert_eq!(calls.len(), 2);
    let eml = String::from_utf8_lossy(&calls[1].eml).to_ascii_lowercase();
    assert!(eml.contains("in-reply-to: <source@example.test>"), "{eml}");
    assert!(
        eml.contains("references: <root@example.test> <source@example.test>"),
        "{eml}"
    );

    let acct = ctx.account_id.as_str().to_owned();
    let rfc = resent.rfc_message_id.clone();
    let sent_thread: String = ctx
        .core
        .read_pool
        .read("edited_reply_sent_thread", move |conn| {
            conn.query_row(
                "SELECT thread_id FROM messages \
                 WHERE account_id = ?1 AND rfc_message_id = ?2 AND standard_folder = 'sent'",
                rusqlite::params![acct, rfc],
                |row| row.get(0),
            )
        })
        .await
        .expect("edited reply sent row");
    assert_eq!(sent_thread, thread_id.as_str());

    ctx.finish().await;
}

#[tokio::test]
async fn missing_smtp_password_fails_the_item_without_calling_smtp() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot("missing-smtp-pass", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    ctx.creds
        .delete(&ctx.account_id, CredentialSlot::SmtpPass)
        .expect("delete smtp password");

    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    assert_eq!(
        ctx.wait_terminal(&item.outbox_id).await,
        Some(item.outbox_id.clone())
    );
    let failed = ctx.stored_item(&item.outbox_id).await.expect("outbox row");
    assert_eq!(failed.state, OutboxState::Failed);
    assert_eq!(failed.error_class.as_deref(), Some("credentials"));
    assert!(
        smtp.calls().is_empty(),
        "missing credentials never reach SMTP"
    );
    let snapshot = ctx.core.snapshot().await.expect("snapshot");
    assert!(
        snapshot
            .outbox_items
            .iter()
            .any(|row| row.outbox_id == item.outbox_id),
        "the failed item stays visible in the outbox banner"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn smtp_auth_user_envelope_mode_uses_the_login_not_the_identity() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot(
        "envelope-auth-user",
        ProviderKind::Custom,
        Arc::clone(&smtp),
    )
    .await;
    {
        let acct = ctx.account_id.as_str().to_owned();
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("switch_envelope_mode", move |conn| {
                conn.execute(
                    "UPDATE sender_identities SET email_address = 'other@example.test' \
                     WHERE account_id = ?1 AND is_default = 1",
                    rusqlite::params![acct],
                )?;
                conn.execute(
                    "UPDATE accounts SET envelope_from_mode = 'smtp_auth_user' \
                     WHERE account_id = ?1",
                    rusqlite::params![acct],
                )?;
                Ok(())
            })
            .await
            .expect("update identity and envelope mode");
    }

    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    assert_eq!(item.from_email, "other@example.test");
    let calls = smtp.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].envelope_from, "me@example.com");
    let eml = String::from_utf8_lossy(&calls[0].eml).to_ascii_lowercase();
    assert!(
        eml.lines()
            .any(|line| line.starts_with("from:") && line.contains("other@example.test")),
        "{eml}"
    );

    ctx.finish().await;
}

#[tokio::test]
async fn send_draft_lowercases_message_id_domain_and_outbox_reconciliation_is_case_insensitive() {
    let smtp = Arc::new(RecordingSmtp::ok());
    let ctx = boot(
        "lowercase-msgid-domain",
        ProviderKind::Gmail,
        Arc::clone(&smtp),
    )
    .await;
    {
        let acct = ctx.account_id.as_str().to_owned();
        let guard = ctx.core.store.lock().await;
        guard
            .as_ref()
            .expect("store")
            .write_immediate("uppercase_identity_domain", move |conn| {
                conn.execute(
                    "UPDATE sender_identities SET email_address = 'Me@Gmail.COM' \
                     WHERE account_id = ?1 AND is_default = 1",
                    rusqlite::params![acct],
                )?;
                Ok(())
            })
            .await
            .expect("update identity");
    }

    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;
    let item = ctx
        .core
        .send_draft(ctx.send_request(draft_id))
        .await
        .expect("send draft");
    ctx.wait_terminal(&item.outbox_id).await;

    assert!(
        item.rfc_message_id.ends_with("@gmail.com"),
        "outbound rfc_message_id domain must be lowercased, got: {}",
        item.rfc_message_id
    );

    // VG-2: verify case-insensitive reconciliation across recover_outbox_states,
    // recover_stranded_sending_outbox, reconcile_outbox_if_sent, and complete_outbox_send.
    let guard = ctx.core.store.lock().await;
    let store = guard.as_ref().expect("store");
    let acct_id = ctx.account_id.clone();

    // Seed a synced Sent row with lowercase domain `mixed-case@gmail.com`.
    {
        let acct = acct_id.as_str().to_owned();
        let tid = ThreadId::new_v7().as_str().to_owned();
        let mid = MessageId::new_v7().as_str().to_owned();
        store
            .write_immediate("seed_lowercase_sent", move |conn| {
                conn.execute(
                    "INSERT INTO threads (thread_id, account_id, subject, snippet, latest_message_at, \
                        latest_message_at_ms, is_unread, is_starred, message_count, created_at_ms, updated_at_ms) \
                     VALUES (?1, ?2, 'S', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 1, 1000, 1000)",
                    rusqlite::params![&tid, &acct],
                )?;
                conn.execute(
                    "INSERT INTO messages (
                        message_id, account_id, thread_id, standard_folder,
                        remote_folder_name, uidvalidity, uid, rfc_message_id,
                        from_name, from_address, subject, snippet,
                        received_at, received_at_ms, size_bytes, is_unread, is_starred,
                        has_attachments, body_state, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, 'sent', '[Gmail]/Sent Mail', 1, 42, 'mixed-case@gmail.com',
                        'Me', 'me@gmail.com', 'S', '', '2026-12-01T00:00:00Z', 1000, 32,
                        0, 0, 0, 'Cached', 1000, 1000
                     )",
                    rusqlite::params![&mid, &acct, &tid],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    let seed_outbox = |oid: OutboxId, state: &'static str, rfc: &'static str| {
        let acct = acct_id.as_str().to_owned();
        let oid_s = oid.as_str().to_owned();
        async move {
            store
                .write_immediate("seed_mixed_outbox", move |conn| {
                    conn.execute(
                        "INSERT INTO outbox_items (
                            outbox_id, account_id, from_display_name, from_email, rfc_message_id,
                            state, eml_blob_path, created_at, created_at_ms, updated_at, updated_at_ms
                         ) VALUES (?1, ?2, 'Me', 'Me@Gmail.COM', ?3, ?4, 'sent.eml', \
                            '2026-12-01T00:00:00Z', 1000, '2026-12-01T00:00:00Z', 1000)",
                        rusqlite::params![oid_s, acct, rfc, state],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
    };

    // 1. reconcile_outbox_if_sent matches mixed-case rfc_message_id.
    let ob1 = OutboxId::new_v7();
    seed_outbox(ob1.clone(), "uncertain", "MIXED-CASE@Gmail.COM").await;
    assert!(
        store
            .reconcile_outbox_if_sent(&acct_id, &ob1)
            .await
            .unwrap()
    );
    assert!(store.load_outbox_item(&ob1).await.unwrap().is_none());

    // 2. recover_outbox_states deletes uncertain mixed-case row proven delivered in Sent.
    let ob2 = OutboxId::new_v7();
    seed_outbox(ob2.clone(), "sending", "Mixed-Case@Gmail.COM").await;
    store.recover_outbox_states().await.unwrap();
    assert!(store.load_outbox_item(&ob2).await.unwrap().is_none());

    // 3. recover_stranded_sending_outbox deletes and returns mixed-case outbox id.
    let ob3 = OutboxId::new_v7();
    seed_outbox(ob3.clone(), "sending", "MIXED-CASE@GMAIL.COM").await;
    let reconciled = store
        .recover_stranded_sending_outbox(&acct_id)
        .await
        .unwrap();
    assert_eq!(reconciled, vec![ob3.clone()]);

    // 4. complete_outbox_send returns Ok(false) (no duplicate local Sent row) on mixed-case match.
    let ob4 = OutboxId::new_v7();
    seed_outbox(ob4.clone(), "sending", "Mixed-Case@Gmail.COM").await;
    let inserted = store
        .complete_outbox_send(crate::store::CompleteOutboxSend {
            account_id: acct_id.clone(),
            outbox_id: ob4.clone(),
            thread_id: None,
            message_id: MessageId::new_v7(),
            rfc_message_id: String::from("Mixed-Case@Gmail.COM"),
            from_name: String::from("Me"),
            from_address: String::from("Me@Gmail.COM"),
            to_addrs: vec![String::from("to@example.test")],
            cc_addrs: Vec::new(),
            subject: String::from("S"),
            body_plain: String::from("Body"),
            snippet: String::from("Body"),
            in_reply_to: None,
            references: Vec::new(),
            size_bytes: 32,
            received_at: String::from("2026-12-01T00:00:00Z"),
            received_at_ms: 1000,
            attachments: Vec::new(),
            append_to_sent: false,
        })
        .await
        .unwrap();
    assert!(
        !inserted,
        "already-synced mixed-case Sent copy suppresses duplicate"
    );
    assert!(store.load_outbox_item(&ob4).await.unwrap().is_none());
    drop(guard);

    ctx.finish().await;
}
