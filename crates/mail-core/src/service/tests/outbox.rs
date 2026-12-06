//! Story 4.3 outbox: durable submission, EML/blob shape, provider-aware Sent completion, failure
//! classes, and account-removal blob purge.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use crate::credentials::InMemoryCredentialStore;
use crate::domain::{
    AccountId, AddAccountRequest, DraftId, DraftPrefill, OutboxId, OutboxState, ProviderKind,
    SaveDraftRequest, StandardFolder, TlsMode,
};
use crate::net::{BoxFuture, ConnectionParams, SmtpBackend, SmtpFailure, SmtpSendRequest};
use crate::service::CoreHandle;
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

struct Ctx {
    root: PathBuf,
    paths: AppPaths,
    core: Arc<CoreHandle>,
    account_id: AccountId,
}

async fn boot(tag: &str, provider: ProviderKind, smtp: Arc<RecordingSmtp>) -> Ctx {
    let root = std::env::temp_dir().join(format!("m41l-outbox-{tag}-{}", uuid::Uuid::new_v4()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let core = Arc::new(
        CoreHandle::boot_with_ports(
            paths.clone(),
            Arc::new(InMemoryCredentialStore::new()),
            Arc::new(StubImap::ok()),
            smtp as Arc<dyn SmtpBackend>,
        )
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
    let (message_id, attachment_count, blob_uuid, filename): (String, i64, String, String) =
        ctx.core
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
    let ctx = boot("missing-attachment", ProviderKind::Custom, Arc::clone(&smtp)).await;
    let draft_id = ctx.seed_draft(&["to@example.test"], &[], &[]).await;

    let source = ctx.root.join("gone.pdf");
    std::fs::write(&source, b"pdf-bytes").expect("write source");
    let attachment = ctx
        .core
        .add_draft_attachment_from_path(&draft_id, source)
        .await
        .expect("add attachment");
    std::fs::remove_file(
        ctx.paths
            .draft_blob_path(&ctx.account_id, &draft_id, &attachment.attachment_id),
    )
    .expect("remove draft blob");

    assert_eq!(
        ctx.core
            .send_draft(ctx.send_request(draft_id.clone()))
            .await
            .expect_err("missing attachment must fail"),
        crate::error::CoreError::Validation("Attachment unavailable")
    );
    assert!(ctx.core.load_draft(&draft_id).await.expect("load").is_some());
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
    let draft_id = ctx
        .seed_draft(&["to@example.test"], &[], &["hidden@example.test"])
        .await;

    let mut request = ctx.send_request(draft_id);
    request.bcc_addrs = vec![String::from("hidden@example.test")];
    let item = ctx.core.send_draft(request).await.expect("send");
    ctx.wait_terminal(&item.outbox_id).await;

    let calls = smtp.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .recipients
            .iter()
            .any(|addr| addr == "hidden@example.test")
    );
    let eml = String::from_utf8_lossy(&calls[0].eml).to_ascii_lowercase();
    assert!(!eml.contains("\r\nbcc:"));
    assert!(!eml.contains("\nbcc:"));
    assert!(eml.contains("to: to@example.test"));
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
    assert!(
        !ctx.paths
            .outbox_blobs_dir()
            .join(ctx.account_id.as_str())
            .exists(),
        "account removal purges outbox blobs"
    );

    ctx.finish().await;
}
