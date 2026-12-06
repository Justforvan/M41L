//! Durable outbox facade: canonical EML construction, Copy-Commit-Sweep submission, the
//! per-account pooled SMTP worker, provider-aware local Sent completion, and append enqueue.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::Timestamp;
use lettre::address::Address;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use mail_parser::MessageParser;
use mail_render::plain::normalize_preview_snippet;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::CoreHandle;
use crate::credentials::{CredentialSlot, CredentialStore};
use crate::domain::{
    AccountId, AccountSummary, DraftAttachment, DraftId, DraftKind, LocalDraft, OutboxAttachment,
    OutboxId, OutboxItem, OutboxState, SaveDraftRequest, SenderIdentity, SenderIdentityId,
};
use crate::error::CoreError;
use crate::net::{SmtpBackend, SmtpSendRequest};
use crate::service::RefreshSignal;
use crate::storage_paths::AppPaths;
use crate::store::{
    CompleteOutboxSend, LocalSentAttachment, SqliteStore, expected_draft_blob_path,
    expected_outbox_attachment_path, expected_outbox_eml_path,
};
use crate::sync::SyncSupervisor;
use crate::sync::ingest::PREVIEW_SNIPPET_MAX_CHARS;
use crate::sync::threading::parse_reference_ids;

const OUTBOX_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

#[derive(Clone)]
enum OutboxCommand {
    Submit(OutboxId),
    Retry(OutboxId),
    Shutdown,
}

struct OutboxEntry {
    cmd_tx: mpsc::UnboundedSender<OutboxCommand>,
    cancelled: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// Supervises one serial outbox worker per account and owns the per-account SMTP pools.
pub struct OutboxSupervisor {
    paths: AppPaths,
    store: Arc<Mutex<Option<SqliteStore>>>,
    credentials: Arc<dyn CredentialStore>,
    smtp: Arc<dyn SmtpBackend>,
    sync_supervisor: Arc<SyncSupervisor>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
    workers: Mutex<HashMap<AccountId, OutboxEntry>>,
    stopped_accounts: StdMutex<HashSet<AccountId>>,
    shut_down: AtomicBool,
}

impl OutboxSupervisor {
    pub fn new(
        paths: AppPaths,
        store: Arc<Mutex<Option<SqliteStore>>>,
        credentials: Arc<dyn CredentialStore>,
        smtp: Arc<dyn SmtpBackend>,
        sync_supervisor: Arc<SyncSupervisor>,
        refresh_tx: broadcast::Sender<RefreshSignal>,
    ) -> Self {
        Self {
            paths,
            store,
            credentials,
            smtp,
            sync_supervisor,
            refresh_tx,
            workers: Mutex::new(HashMap::new()),
            stopped_accounts: StdMutex::new(HashSet::new()),
            shut_down: AtomicBool::new(false),
        }
    }

    /// Queues one item and starts the account's worker when it is not already running.
    pub async fn submit(&self, account_id: AccountId, outbox_id: OutboxId) {
        self.enqueue(account_id, OutboxCommand::Submit(outbox_id))
            .await;
    }

    /// Queues an explicit user retry for a row already claimed as `sending` by the facade.
    /// Returns `false` when shutdown, removal, or a lost worker prevents dispatch.
    pub async fn retry(&self, account_id: AccountId, outbox_id: OutboxId) -> bool {
        self.enqueue(account_id, OutboxCommand::Retry(outbox_id))
            .await
    }

    async fn enqueue(&self, account_id: AccountId, command: OutboxCommand) -> bool {
        if self.shut_down.load(Ordering::SeqCst)
            || self
                .stopped_accounts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&account_id)
        {
            return false;
        }
        let mut guard = self.workers.lock().await;
        if self.shut_down.load(Ordering::SeqCst)
            || self
                .stopped_accounts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&account_id)
        {
            return false;
        }
        if let Some(entry) = guard.get(&account_id)
            && entry.cmd_tx.send(command.clone()).is_ok()
        {
            return true;
        }
        guard.remove(&account_id);

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let ctx = OutboxWorkerContext {
            account_id: account_id.clone(),
            paths: self.paths.clone(),
            store: Arc::clone(&self.store),
            credentials: Arc::clone(&self.credentials),
            smtp: Arc::clone(&self.smtp),
            sync_supervisor: Arc::clone(&self.sync_supervisor),
            refresh_tx: self.refresh_tx.clone(),
            cancelled: Arc::clone(&cancelled),
        };
        let handle = tokio::spawn(run_outbox_worker(ctx, cmd_rx));
        let _ = cmd_tx.send(command);
        guard.insert(
            account_id,
            OutboxEntry {
                cmd_tx,
                cancelled,
                handle,
            },
        );
        true
    }

    /// Stops scheduling new sends, lets the in-flight send finish, joins the worker, and drops
    /// the account's pooled SMTP transport before account removal.
    pub async fn stop_and_join_account(&self, account_id: &AccountId) {
        self.stopped_accounts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(account_id.clone());
        let entry = {
            let mut guard = self.workers.lock().await;
            guard.remove(account_id)
        };
        if let Some(entry) = entry {
            entry.cancelled.store(true, Ordering::SeqCst);
            let _ = entry.cmd_tx.send(OutboxCommand::Shutdown);
            let _ = entry.handle.await;
        }
        self.smtp.drop_account(account_id);
    }

    /// Clears the removal stop marker and resubmits Pending rows when Step 2 fails and the
    /// account continues to exist.
    pub async fn resume_account(&self, account_id: &AccountId) {
        // Recover before clearing the stop marker so a concurrently dispatched send cannot be swept.
        let recovered = {
            let guard = self.store.lock().await;
            match guard.as_ref() {
                Some(store) => store.recover_stranded_sending_outbox(account_id).await,
                None => return,
            }
        };
        match recovered {
            Ok(0) => {}
            Ok(_) => {
                let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
            }
            Err(err) => tracing::warn!(
                target: "mail_core::outbox",
                account_id = %account_id,
                error = %err,
                "outbox_resume_recovery_failed"
            ),
        }
        self.stopped_accounts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(account_id);
        let pending = {
            let guard = self.store.lock().await;
            match guard.as_ref() {
                Some(store) => store.list_pending_outbox_ids(account_id).await,
                None => return,
            }
        };
        match pending {
            Ok(pending) => {
                for outbox_id in pending {
                    self.submit(account_id.clone(), outbox_id).await;
                }
            }
            Err(err) => tracing::warn!(
                target: "mail_core::outbox",
                account_id = %account_id,
                error = %err,
                "outbox_resume_pending_load_failed"
            ),
        }
    }

    /// Drops the pooled transport after connection edits without restarting an idle worker.
    pub fn drop_transport(&self, account_id: &AccountId) {
        self.smtp.drop_account(account_id);
    }

    /// Stops and joins every outbox worker during graceful shutdown.
    pub async fn shutdown_all(&self) {
        self.shut_down.store(true, Ordering::SeqCst);
        let entries: Vec<OutboxEntry> = {
            let mut guard = self.workers.lock().await;
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in &entries {
            entry.cancelled.store(true, Ordering::SeqCst);
            let _ = entry.cmd_tx.send(OutboxCommand::Shutdown);
        }
        for entry in entries {
            let _ = entry.handle.await;
        }
    }
}

struct OutboxWorkerContext {
    account_id: AccountId,
    paths: AppPaths,
    store: Arc<Mutex<Option<SqliteStore>>>,
    credentials: Arc<dyn CredentialStore>,
    smtp: Arc<dyn SmtpBackend>,
    sync_supervisor: Arc<SyncSupervisor>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
    cancelled: Arc<AtomicBool>,
}

async fn run_outbox_worker(
    ctx: OutboxWorkerContext,
    mut cmd_rx: mpsc::UnboundedReceiver<OutboxCommand>,
) {
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            OutboxCommand::Submit(outbox_id) => {
                if ctx.cancelled.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(err) = process_outbox_item(&ctx, &outbox_id, false).await {
                    tracing::warn!(
                        target: "mail_core::outbox",
                        account_id = %ctx.account_id,
                        outbox_id = %outbox_id,
                        error = %err,
                        "outbox_item_failed"
                    );
                }
            }
            OutboxCommand::Retry(outbox_id) => {
                if ctx.cancelled.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(err) = process_outbox_item(&ctx, &outbox_id, true).await {
                    tracing::warn!(
                        target: "mail_core::outbox",
                        account_id = %ctx.account_id,
                        outbox_id = %outbox_id,
                        error = %err,
                        "outbox_retry_failed"
                    );
                }
            }
            OutboxCommand::Shutdown => break,
        }
    }
}

async fn process_outbox_item(
    ctx: &OutboxWorkerContext,
    outbox_id: &OutboxId,
    manual_retry: bool,
) -> Result<(), CoreError> {
    let item = {
        let guard = ctx.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "outbox_send",
                reason: "core_shut_down",
            });
        };
        store.load_outbox_item(outbox_id).await?
    };
    let Some(item) = item else {
        return Ok(());
    };
    if item.account_id != ctx.account_id {
        return Ok(());
    }

    if manual_retry {
        // The facade already performed the ManualRetry CAS; a different worker may have won.
        if item.state != OutboxState::Sending {
            return Ok(());
        }
    } else {
        if item.state != OutboxState::Pending {
            return Ok(());
        }
        let won = {
            let guard = ctx.store.lock().await;
            let Some(store) = guard.as_ref() else {
                return Err(CoreError::Runtime {
                    op: "outbox_send",
                    reason: "core_shut_down",
                });
            };
            store
                .cas_outbox_state(
                    &ctx.account_id,
                    outbox_id,
                    OutboxState::Pending,
                    OutboxState::Sending,
                )
                .await?
        };
        if !won {
            return Ok(());
        }
    }

    let account = {
        let guard = ctx.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "outbox_send",
                reason: "core_shut_down",
            });
        };
        store.load_account_summary(&ctx.account_id).await
    };
    let account = match account {
        Ok(Some(account)) => account,
        Ok(None) => {
            fail_item(ctx, outbox_id, None, "account_missing", OutboxState::Failed).await;
            return Ok(());
        }
        Err(err) => {
            fail_item(ctx, outbox_id, None, "account_load", OutboxState::Failed).await;
            tracing::warn!(
                target: "mail_core::outbox",
                account_id = %ctx.account_id,
                outbox_id = %outbox_id,
                error = %err,
                "outbox_account_load_failed"
            );
            return Ok(());
        }
    };

    let eml = {
        let paths = ctx.paths.clone();
        let acct = ctx.account_id.clone();
        let id = outbox_id.clone();
        tokio::task::spawn_blocking(move || paths.read_outbox_eml_verified(&acct, &id)).await
    };
    let eml = match eml {
        Ok(Ok(eml)) => eml,
        Ok(Err(err)) => {
            fail_item(
                ctx,
                outbox_id,
                None,
                "outbox_local_read",
                OutboxState::Failed,
            )
            .await;
            tracing::warn!(
                target: "mail_core::outbox",
                account_id = %ctx.account_id,
                outbox_id = %outbox_id,
                error = %err,
                "outbox_local_read_failed"
            );
            return Ok(());
        }
        Err(_) => {
            fail_item(
                ctx,
                outbox_id,
                None,
                "outbox_local_read",
                OutboxState::Failed,
            )
            .await;
            tracing::warn!(
                target: "mail_core::outbox",
                account_id = %ctx.account_id,
                outbox_id = %outbox_id,
                "outbox_local_read_task_panicked"
            );
            return Ok(());
        }
    };
    let Some(eml) = eml else {
        fail_item(
            ctx,
            outbox_id,
            None,
            "outbox_blob_missing",
            OutboxState::Failed,
        )
        .await;
        return Ok(());
    };

    let password = {
        let creds = Arc::clone(&ctx.credentials);
        let acct = ctx.account_id.clone();
        match tokio::task::spawn_blocking(move || creds.get(&acct, CredentialSlot::SmtpPass)).await
        {
            Ok(Ok(pass)) => pass,
            _ => {
                fail_item(ctx, outbox_id, None, "credentials", OutboxState::Failed).await;
                return Ok(());
            }
        }
    };

    let envelope_from = match account.envelope_from_mode {
        crate::domain::EnvelopeFromMode::SenderIdentity => item.from_email.clone(),
        crate::domain::EnvelopeFromMode::SmtpAuthUser => account.smtp_username.clone(),
    };
    let request = SmtpSendRequest {
        account_id: ctx.account_id.clone(),
        host: account.smtp_host.clone(),
        port: account.smtp_port,
        tls_mode: account.smtp_tls_mode,
        username: account.smtp_username.clone(),
        password,
        envelope_from,
        recipients: item
            .to_addrs
            .iter()
            .chain(item.cc_addrs.iter())
            .chain(item.bcc_addrs.iter())
            .cloned()
            .collect(),
        eml: eml.clone(),
    };

    let send_result = tokio::time::timeout(OUTBOX_SEND_TIMEOUT, ctx.smtp.send_raw(request)).await;
    match send_result {
        Err(_) => {
            if reconcile_if_sent(ctx, &item).await {
                return Ok(());
            }
            fail_item(ctx, outbox_id, None, "smtp_timeout", OutboxState::Uncertain).await;
        }
        Ok(Err(failure)) => {
            let state = if failure.delivery_unknown {
                OutboxState::Uncertain
            } else {
                OutboxState::Failed
            };
            if state == OutboxState::Uncertain && reconcile_if_sent(ctx, &item).await {
                return Ok(());
            }
            fail_item(ctx, outbox_id, failure.code, failure.class, state).await;
            tracing::warn!(
                target: "mail_core::outbox",
                account_id = %ctx.account_id,
                outbox_id = %outbox_id,
                state = state.as_db_str(),
                class = failure.class,
                code = failure.code.unwrap_or(0),
                "outbox_delivery_failed"
            );
        }
        Ok(Ok(())) => match complete_local_sent(ctx, &item, &eml, account.auto_saves_sent).await {
            Ok(append_enqueued) => {
                let _ = ctx
                    .refresh_tx
                    .send(RefreshSignal::MailboxUpdated(ctx.account_id.clone()));
                let _ = ctx.refresh_tx.send(RefreshSignal::SnapshotChanged);
                if append_enqueued {
                    ctx.sync_supervisor.wake_account(&ctx.account_id).await;
                }
            }
            Err(err) => {
                fail_item(
                    ctx,
                    outbox_id,
                    None,
                    "local_persist_failed",
                    OutboxState::Uncertain,
                )
                .await;
                tracing::warn!(
                    target: "mail_core::outbox",
                    account_id = %ctx.account_id,
                    outbox_id = %outbox_id,
                    error = %err,
                    "outbox_local_sent_failed"
                );
            }
        },
    }
    Ok(())
}

async fn reconcile_if_sent(ctx: &OutboxWorkerContext, item: &OutboxItem) -> bool {
    let reconciled = {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => {
                store
                    .reconcile_outbox_if_sent(&item.account_id, &item.outbox_id)
                    .await
            }
            None => Ok(false),
        }
    };
    match reconciled {
        Ok(true) => {
            let paths = ctx.paths.clone();
            let acct = item.account_id.clone();
            let oid = item.outbox_id.clone();
            let _ = tokio::task::spawn_blocking(move || paths.purge_outbox_blobs(&acct, &oid))
                .await;
            let _ = ctx.refresh_tx.send(RefreshSignal::SnapshotChanged);
            true
        }
        Ok(false) => false,
        Err(err) => {
            tracing::warn!(
                target: "mail_core::outbox",
                account_id = %ctx.account_id,
                outbox_id = %item.outbox_id,
                error = %err,
                "outbox_reconcile_failed"
            );
            false
        }
    }
}

async fn fail_item(
    ctx: &OutboxWorkerContext,
    outbox_id: &OutboxId,
    code: Option<u16>,
    class: &'static str,
    state: OutboxState,
) {
    let guard = ctx.store.lock().await;
    let Some(store) = guard.as_ref() else {
        return;
    };
    if let Err(err) = store
        .fail_outbox_send(&ctx.account_id, outbox_id, state, code, class)
        .await
    {
        tracing::warn!(
            target: "mail_core::outbox",
            account_id = %ctx.account_id,
            outbox_id = %outbox_id,
            error = %err,
            "outbox_failure_persist_failed"
        );
    } else {
        let _ = ctx.refresh_tx.send(RefreshSignal::SnapshotChanged);
    }
}

async fn complete_local_sent(
    ctx: &OutboxWorkerContext,
    item: &OutboxItem,
    eml: &[u8],
    auto_saves_sent: bool,
) -> Result<bool, CoreError> {
    let parsed = MessageParser::default().parse(eml);
    let body_plain = parsed
        .as_ref()
        .and_then(|message| message.body_text(0))
        .map(|body| body.into_owned())
        .unwrap_or_default();
    let snippet = normalize_preview_snippet(&body_plain, PREVIEW_SNIPPET_MAX_CHARS);
    let in_reply_to = parsed.as_ref().and_then(|message| {
        let raws: Vec<&str> = message
            .in_reply_to()
            .map(|list| list.iter().collect())
            .unwrap_or_default();
        parse_reference_ids(&raws, None).into_iter().next()
    });
    let references = parsed
        .as_ref()
        .map(|message| {
            let raws: Vec<&str> = message
                .references()
                .map(|list| list.iter().collect())
                .unwrap_or_default();
            parse_reference_ids(&raws, None)
        })
        .unwrap_or_default();

    let message_id = crate::domain::MessageId::new_v7();
    let paths = ctx.paths.clone();
    let acct = ctx.account_id.clone();
    let oid = item.outbox_id.clone();
    let items = item.attachments.clone();
    let mid = message_id.clone();
    let copied =
        tokio::task::spawn_blocking(move || -> Result<Vec<LocalSentAttachment>, CoreError> {
            let mut out = Vec::with_capacity(items.len());
            for att in &items {
                let Some(bytes) =
                    paths.read_outbox_attachment_verified(&acct, &oid, &att.attachment_id)?
                else {
                    return Err(CoreError::Validation("Attachment unavailable"));
                };
                let blob_uuid = Uuid::now_v7().to_string();
                paths.write_blob_atomic(&acct, &mid, &blob_uuid, &bytes)?;
                out.push(LocalSentAttachment {
                    attachment_id: att.attachment_id.clone(),
                    blob_uuid,
                    filename: att.filename.clone(),
                    mime_type: att.mime_type.clone(),
                    size_bytes: bytes.len() as u64,
                });
            }
            Ok(out)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "complete_local_sent",
            reason: "copy_task_panicked",
        })?;
    let attachments = match copied {
        Ok(copied) => copied,
        Err(err) => {
            let paths = ctx.paths.clone();
            let acct = ctx.account_id.clone();
            let mid = message_id.clone();
            let _ =
                tokio::task::spawn_blocking(move || paths.purge_message_blobs(&acct, &mid)).await;
            return Err(err);
        }
    };

    let now = Timestamp::now();
    let done = CompleteOutboxSend {
        account_id: ctx.account_id.clone(),
        outbox_id: item.outbox_id.clone(),
        thread_id: item.thread_id.clone(),
        message_id: message_id.clone(),
        rfc_message_id: item.rfc_message_id.clone(),
        from_name: item.from_display_name.clone(),
        from_address: item.from_email.clone(),
        to_addrs: item.to_addrs.clone(),
        cc_addrs: item.cc_addrs.clone(),
        subject: item.subject.clone(),
        body_plain,
        snippet,
        in_reply_to,
        references,
        size_bytes: eml.len() as u64,
        received_at: now.to_string(),
        received_at_ms: now.as_millisecond(),
        attachments,
        append_to_sent: !auto_saves_sent,
    };

    let complete_result = {
        let guard = ctx.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "complete_local_sent",
                reason: "core_shut_down",
            });
        };
        store.complete_outbox_send(done).await
    };
    let inserted = match complete_result {
        Ok(inserted) => inserted,
        Err(err) => {
            let paths = ctx.paths.clone();
            let acct = ctx.account_id.clone();
            let mid = message_id.clone();
            let _ =
                tokio::task::spawn_blocking(move || paths.purge_message_blobs(&acct, &mid)).await;
            return Err(err);
        }
    };

    if !inserted {
        let paths = ctx.paths.clone();
        let acct = ctx.account_id.clone();
        let mid = message_id.clone();
        let _ = tokio::task::spawn_blocking(move || paths.purge_message_blobs(&acct, &mid)).await;
    }
    if !inserted || auto_saves_sent {
        let paths = ctx.paths.clone();
        let acct = ctx.account_id.clone();
        let oid = item.outbox_id.clone();
        let _ = tokio::task::spawn_blocking(move || paths.purge_outbox_blobs(&acct, &oid)).await;
    }
    Ok(inserted && !auto_saves_sent)
}

impl CoreHandle {
    /// Claims one `Failed`/`Uncertain` row with a `ManualRetry` CAS and dispatches the worker with
    /// the stored EML and Message-ID. A lost CAS is refused without a second send.
    pub async fn retry_outbox_item(&self, outbox_id: &OutboxId) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "retry_outbox_item",
                reason: "core_shut_down",
            });
        }
        let item = self.load_outbox_item_row(outbox_id).await?;
        let Some(item) = item else {
            return Err(CoreError::Validation("Outbox item not retryable"));
        };
        self.ensure_not_fenced(&item.account_id)?;
        if !matches!(item.state, OutboxState::Failed | OutboxState::Uncertain) {
            return Err(CoreError::Validation("Outbox item not retryable"));
        }

        let won = {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                return Err(CoreError::Runtime {
                    op: "retry_outbox_item",
                    reason: "core_shut_down",
                });
            };
            store
                .retry_outbox_item_cas(&item.account_id, outbox_id)
                .await?
        };
        if !won {
            return Err(CoreError::Validation("Outbox item not retryable"));
        }

        let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
        if !self.shut_down.load(Ordering::SeqCst)
            && self.ensure_not_fenced(&item.account_id).is_ok()
            && self
                .outbox_supervisor
                .retry(item.account_id.clone(), outbox_id.clone())
                .await
        {
            return Ok(());
        }
        // No worker can send this claim: restore the original retryable state.
        {
            let guard = self.store.lock().await;
            if let Some(store) = guard.as_ref() {
                let _ = store
                    .cas_outbox_state(&item.account_id, outbox_id, OutboxState::Sending, item.state)
                    .await;
            }
        }
        let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
        Ok(())
    }

    /// Deletes one `Pending`/`Failed`/`Uncertain` row and prunes its outbox blobs. `Sending` and
    /// `Sent` rows are refused.
    pub async fn discard_outbox_item(&self, outbox_id: &OutboxId) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "discard_outbox_item",
                reason: "core_shut_down",
            });
        }
        let item = self.load_outbox_item_row(outbox_id).await?;
        let Some(item) = item else {
            return Ok(());
        };
        self.ensure_not_fenced(&item.account_id)?;
        if !matches!(
            item.state,
            OutboxState::Pending | OutboxState::Failed | OutboxState::Uncertain
        ) {
            return Err(CoreError::Validation("Outbox item not discardable"));
        }

        let deleted = {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                return Err(CoreError::Runtime {
                    op: "discard_outbox_item",
                    reason: "core_shut_down",
                });
            };
            store
                .discard_unsent_outbox_item(&item.account_id, outbox_id)
                .await?
        };
        if !deleted {
            return Err(CoreError::Validation("Outbox item not discardable"));
        }
        self.purge_outbox_blobs_best_effort(&item.account_id, outbox_id)
            .await;
        let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
        Ok(())
    }

    /// Copies a `Failed`/`Uncertain` item back into a fresh Composer Local Draft (plain body,
    /// reply headers, attachment snapshots), then deletes the outbox row and its blobs.
    pub async fn edit_outbox_item(&self, outbox_id: &OutboxId) -> Result<LocalDraft, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "edit_outbox_item",
                reason: "core_shut_down",
            });
        }
        let item = self.load_outbox_item_row(outbox_id).await?;
        let Some(item) = item else {
            return Err(CoreError::Validation("Outbox item not editable"));
        };
        self.ensure_not_fenced(&item.account_id)?;
        if !matches!(item.state, OutboxState::Failed | OutboxState::Uncertain) {
            return Err(CoreError::Validation("Outbox item not editable"));
        }

        let paths = self.paths.clone();
        let acct = item.account_id.clone();
        let oid = item.outbox_id.clone();
        let attachments = item.attachments.clone();
        let draft_id = DraftId::new_v7();
        let draft_id_for_blobs = draft_id.clone();
        let prepared = tokio::task::spawn_blocking(
            move || -> Result<(Vec<u8>, Vec<DraftAttachment>), CoreError> {
                let eml = paths
                    .read_outbox_eml_verified(&acct, &oid)?
                    .ok_or(CoreError::Validation("Outbox content unavailable"))?;
                let mut records = Vec::with_capacity(attachments.len());
                for att in &attachments {
                    let Some(bytes) =
                        paths.read_outbox_attachment_verified(&acct, &oid, &att.attachment_id)?
                    else {
                        return Err(CoreError::Validation("Attachment unavailable"));
                    };
                    paths.write_draft_blob_atomic(
                        &acct,
                        &draft_id_for_blobs,
                        &att.attachment_id,
                        &bytes,
                    )?;
                    records.push(DraftAttachment {
                        attachment_id: att.attachment_id.clone(),
                        filename: att.filename.clone(),
                        mime_type: att.mime_type.clone(),
                        size_bytes: bytes.len() as u64,
                        blob_path: expected_draft_blob_path(
                            &acct,
                            &draft_id_for_blobs,
                            &att.attachment_id,
                        ),
                        blob_available: true,
                    });
                }
                Ok((eml, records))
            },
        )
        .await
        .map_err(|_| CoreError::Runtime {
            op: "edit_outbox_item",
            reason: "prepare_task_panicked",
        })?;

        let (eml, draft_attachments) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                self.purge_draft_blobs_best_effort(&item.account_id, &draft_id)
                    .await;
                return Err(err);
            }
        };

        let parsed = MessageParser::default().parse(&eml);
        let body_text = parsed
            .as_ref()
            .and_then(|message| message.body_text(0))
            .map(|body| body.into_owned())
            .unwrap_or_default();
        let in_reply_to = parsed.as_ref().and_then(|message| {
            let raws: Vec<&str> = message
                .in_reply_to()
                .map(|list| list.iter().collect())
                .unwrap_or_default();
            parse_reference_ids(&raws, None).into_iter().next()
        });
        let references = parsed
            .as_ref()
            .map(|message| {
                let raws: Vec<&str> = message
                    .references()
                    .map(|list| list.iter().collect())
                    .unwrap_or_default();
                parse_reference_ids(&raws, None)
            })
            .unwrap_or_default();
        let references_header = (!references.is_empty()).then(|| references.join(" "));

        let now = Timestamp::now();
        let draft = LocalDraft {
            draft_id: draft_id.clone(),
            account_id: item.account_id.clone(),
            thread_id: item.thread_id.clone(),
            draft_kind: DraftKind::Composer,
            sender_identity_id: item.sender_identity_id.clone(),
            to_addrs: item.to_addrs.clone(),
            cc_addrs: item.cc_addrs.clone(),
            bcc_addrs: item.bcc_addrs.clone(),
            subject: item.subject.clone(),
            body_text,
            in_reply_to,
            references_header,
            attachments: draft_attachments,
            updated_at: now.to_string(),
            updated_at_ms: now.as_millisecond(),
        };

        let stored = {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                drop(guard);
                self.purge_draft_blobs_best_effort(&item.account_id, &draft_id)
                    .await;
                return Err(CoreError::Runtime {
                    op: "edit_outbox_item",
                    reason: "core_shut_down",
                });
            };
            store
                .edit_outbox_to_draft(&item.account_id, outbox_id, draft.clone())
                .await
        };
        match stored {
            Ok(true) => {
                self.purge_outbox_blobs_best_effort(&item.account_id, outbox_id)
                    .await;
                let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
                Ok(draft)
            }
            Ok(false) => {
                self.purge_draft_blobs_best_effort(&item.account_id, &draft_id)
                    .await;
                Err(CoreError::Validation("Outbox item not editable"))
            }
            Err(err) => {
                self.purge_draft_blobs_best_effort(&item.account_id, &draft_id)
                    .await;
                Err(err)
            }
        }
    }

    async fn load_outbox_item_row(
        &self,
        outbox_id: &OutboxId,
    ) -> Result<Option<OutboxItem>, CoreError> {
        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "load_outbox_item",
                reason: "core_shut_down",
            });
        };
        store.load_outbox_item(outbox_id).await
    }

    /// Validates recipients, mints one immutable Message-ID, writes `sent.eml` and attachment
    /// snapshot blobs, inserts a Pending outbox row, deletes the draft in the same transaction,
    /// and dispatches the account's outbox worker.
    pub async fn send_draft(&self, req: SaveDraftRequest) -> Result<OutboxItem, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "send_draft",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(&req.account_id)?;

        let recipients =
            crate::domain::parse_recipient_lists(&req.to_addrs, &req.cc_addrs, &req.bcc_addrs)?;

        let draft = self
            .load_draft(&req.draft_id)
            .await?
            .ok_or(CoreError::Validation("Draft not found"))?;
        if draft.account_id != req.account_id {
            return Err(CoreError::Validation("Draft account mismatch"));
        }
        let account = self.load_account_summary(&req.account_id).await?;
        let identity = resolve_sender_identity(&account, req.sender_identity_id.as_ref())?;

        let attachment_bytes = {
            let paths = self.paths.clone();
            let account_id = draft.account_id.clone();
            let draft_id = draft.draft_id.clone();
            let attachments = draft.attachments.clone();
            tokio::task::spawn_blocking(
                move || -> Result<Vec<(DraftAttachment, Vec<u8>)>, CoreError> {
                    let mut out = Vec::with_capacity(attachments.len());
                    for attachment in attachments {
                        match paths.read_draft_blob_verified(
                            &account_id,
                            &draft_id,
                            &attachment.attachment_id,
                        )? {
                            Some(bytes) => out.push((attachment, bytes)),
                            None => {
                                return Err(CoreError::Validation("Attachment unavailable"));
                            }
                        }
                    }
                    Ok(out)
                },
            )
            .await
            .map_err(|_| CoreError::Runtime {
                op: "send_draft",
                reason: "attachment_read_task_panicked",
            })??
        };

        let outbox_id = OutboxId::new_v7();
        let domain = identity
            .email_address
            .rsplit_once('@')
            .map(|(_, domain)| domain)
            .unwrap_or("localhost");
        let rfc_message_id = format!("{}@{}", Uuid::new_v4(), domain);
        let eml = build_canonical_eml(
            &identity.display_name,
            &identity.email_address,
            &recipients.to,
            &recipients.cc,
            &recipients.bcc,
            &req.subject,
            &req.body_text,
            &rfc_message_id,
            draft.in_reply_to.as_deref(),
            draft.references_header.as_deref(),
            &attachment_bytes,
        )?;

        let outbox_attachments: Vec<OutboxAttachment> = attachment_bytes
            .iter()
            .map(|(attachment, bytes)| OutboxAttachment {
                attachment_id: attachment.attachment_id.clone(),
                filename: attachment.filename.clone(),
                mime_type: attachment.mime_type.clone(),
                size_bytes: bytes.len() as u64,
                blob_path: expected_outbox_attachment_path(
                    &req.account_id,
                    &outbox_id,
                    &attachment.attachment_id,
                ),
            })
            .collect();

        let write_result = {
            let paths = self.paths.clone();
            let account_id = req.account_id.clone();
            let outbox_id = outbox_id.clone();
            let eml = eml.clone();
            let attachments = attachment_bytes.clone();
            tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                paths.write_outbox_eml_atomic(&account_id, &outbox_id, &eml)?;
                for (attachment, bytes) in attachments {
                    paths.write_outbox_attachment_atomic(
                        &account_id,
                        &outbox_id,
                        &attachment.attachment_id,
                        &bytes,
                    )?;
                }
                Ok(())
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "send_draft",
                reason: "blob_write_task_panicked",
            })?
        };
        if let Err(err) = write_result {
            self.purge_outbox_blobs_best_effort(&req.account_id, &outbox_id)
                .await;
            return Err(err);
        }

        let now = Timestamp::now();
        let item = OutboxItem {
            outbox_id: outbox_id.clone(),
            account_id: req.account_id.clone(),
            thread_id: draft.thread_id.clone(),
            sender_identity_id: Some(identity.identity_id.clone()),
            from_display_name: identity.display_name.clone(),
            from_email: identity.email_address.clone(),
            rfc_message_id: rfc_message_id.clone(),
            subject: req.subject.clone(),
            to_addrs: recipients.to.clone(),
            cc_addrs: recipients.cc.clone(),
            bcc_addrs: recipients.bcc.clone(),
            state: OutboxState::Pending,
            error_code: None,
            error_class: None,
            eml_blob_path: expected_outbox_eml_path(&req.account_id, &outbox_id),
            attachments: outbox_attachments,
            created_at: now.to_string(),
            created_at_ms: now.as_millisecond(),
            updated_at: now.to_string(),
            updated_at_ms: now.as_millisecond(),
        };

        let insert_result = {
            if self.shut_down.load(Ordering::SeqCst) {
                self.purge_outbox_blobs_best_effort(&req.account_id, &outbox_id)
                    .await;
                return Err(CoreError::Runtime {
                    op: "send_draft",
                    reason: "core_shut_down",
                });
            }
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                drop(guard);
                self.purge_outbox_blobs_best_effort(&req.account_id, &outbox_id)
                    .await;
                return Err(CoreError::Runtime {
                    op: "send_draft",
                    reason: "core_shut_down",
                });
            };
            store
                .insert_outbox_and_delete_draft(item.clone(), req.draft_id.clone())
                .await
        };
        if let Err(err) = insert_result {
            self.purge_outbox_blobs_best_effort(&req.account_id, &outbox_id)
                .await;
            return Err(err);
        }

        // Submission copied every attachment into the outbox snapshot; the draft row is now gone.
        self.purge_draft_blobs_best_effort(&req.account_id, &req.draft_id)
            .await;

        if self.shut_down.load(Ordering::SeqCst)
            || self.ensure_not_fenced(&req.account_id).is_err()
        {
            // The durable row survives for Story 4.4 crash-state recovery; never spawn a
            // worker after shutdown or after the account removal fence.
            return Ok(item);
        }
        self.outbox_supervisor
            .submit(req.account_id.clone(), outbox_id)
            .await;
        let _ = self
            .refresh_tx
            .send(RefreshSignal::MailboxUpdated(req.account_id));
        Ok(item)
    }

    async fn purge_outbox_blobs_best_effort(&self, account_id: &AccountId, outbox_id: &OutboxId) {
        let paths = self.paths.clone();
        let account_id = account_id.clone();
        let outbox_id = outbox_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(err) = paths.purge_outbox_blobs(&account_id, &outbox_id) {
                tracing::warn!(
                    target: "mail_core::outbox",
                    account_id = %account_id,
                    outbox_id = %outbox_id,
                    error = %err,
                    "outbox_blob_cleanup_failed"
                );
            }
        })
        .await;
    }
}

fn resolve_sender_identity<'a>(
    account: &'a AccountSummary,
    requested: Option<&SenderIdentityId>,
) -> Result<&'a SenderIdentity, CoreError> {
    if let Some(id) = requested {
        return account
            .sender_identities
            .iter()
            .find(|identity| &identity.identity_id == id)
            .ok_or(CoreError::Validation("Sender identity not found"));
    }
    account
        .sender_identities
        .iter()
        .find(|identity| identity.is_default)
        .or_else(|| account.sender_identities.first())
        .ok_or(CoreError::Validation("Sender identity not found"))
}

/// Builds the canonical `text/plain` EML with typed headers and attachment parts. Bcc is applied
/// to the builder but lettre drops the Bcc header from `formatted()` output.
#[allow(clippy::too_many_arguments)]
fn build_canonical_eml(
    from_display_name: &str,
    from_email: &str,
    to_addrs: &[String],
    cc_addrs: &[String],
    bcc_addrs: &[String],
    subject: &str,
    body_text: &str,
    rfc_message_id: &str,
    in_reply_to: Option<&str>,
    references_header: Option<&str>,
    attachments: &[(DraftAttachment, Vec<u8>)],
) -> Result<Vec<u8>, CoreError> {
    let from_email = from_email
        .parse::<Address>()
        .map_err(|_| CoreError::Validation("Invalid From email address"))?;
    let display_name = from_display_name
        .replace(['\r', '\n'], " ")
        .trim()
        .to_owned();
    let from = Mailbox::new(
        (!display_name.is_empty()).then_some(display_name),
        from_email,
    );

    let mut builder = Message::builder()
        .message_id(Some(format!("<{rfc_message_id}>")))
        .from(from)
        .date_now()
        .subject(subject.replace(['\r', '\n'], " "));

    for raw in to_addrs {
        builder = builder.to(parse_mailbox(raw)?);
    }
    for raw in cc_addrs {
        builder = builder.cc(parse_mailbox(raw)?);
    }
    for raw in bcc_addrs {
        builder = builder.bcc(parse_mailbox(raw)?);
    }

    if let Some(raw) = in_reply_to {
        let ids = parse_reference_ids(&[raw], None);
        if let Some(id) = ids.first() {
            builder = builder.in_reply_to(format!("<{id}>"));
        }
    }
    if let Some(raw) = references_header {
        let ids = parse_reference_ids(&[raw], None);
        if !ids.is_empty() {
            let header = ids
                .iter()
                .map(|id| format!("<{id}>"))
                .collect::<Vec<_>>()
                .join(" ");
            builder = builder.references(header);
        }
    }

    let message = if attachments.is_empty() {
        builder
            .singlepart(SinglePart::plain(body_text.to_owned()))
            .map_err(|_| CoreError::Runtime {
                op: "build_canonical_eml",
                reason: "message_build_failed",
            })?
    } else {
        let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(body_text.to_owned()));
        for (attachment, bytes) in attachments {
            let content_type = ContentType::parse(&attachment.mime_type)
                .or_else(|_| ContentType::parse("application/octet-stream"))
                .map_err(|_| CoreError::Runtime {
                    op: "build_canonical_eml",
                    reason: "attachment_content_type_unavailable",
                })?;
            multipart = multipart.singlepart(
                Attachment::new(attachment.filename.clone()).body(bytes.clone(), content_type),
            );
        }
        builder
            .multipart(multipart)
            .map_err(|_| CoreError::Runtime {
                op: "build_canonical_eml",
                reason: "message_build_failed",
            })?
    };

    Ok(message.formatted())
}

fn parse_mailbox(raw: &str) -> Result<Mailbox, CoreError> {
    let address = raw
        .trim()
        .parse::<Address>()
        .map_err(|_| CoreError::Validation("Invalid To"))?;
    Ok(Mailbox::new(None, address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::AttachmentId;

    #[test]
    fn canonical_eml_keeps_threading_headers_attachments_and_omits_bcc() {
        let attachment = DraftAttachment {
            attachment_id: AttachmentId::new_v7(),
            filename: String::from("report.txt"),
            mime_type: String::from("text/plain"),
            size_bytes: 5,
            blob_path: String::new(),
            blob_available: true,
        };
        let eml = build_canonical_eml(
            "Me",
            "me@example.test",
            &[String::from("to@example.test")],
            &[String::from("cc@example.test")],
            &[String::from("hidden@example.test")],
            "Outbox subject",
            "Hello",
            "abc@example.test",
            Some("<parent@example.test>"),
            Some("root@example.test parent@example.test"),
            &[(attachment, b"bytes".to_vec())],
        )
        .expect("build eml");

        let text = String::from_utf8_lossy(&eml);
        let lower = text.to_ascii_lowercase();
        assert!(text.contains("Message-ID: <abc@example.test>"));
        assert!(text.contains("In-Reply-To: <parent@example.test>"));
        assert!(
            text.contains("References: <root@example.test> <parent@example.test>"),
            "{text}"
        );
        assert!(!lower.contains("\r\nbcc:"));
        assert!(!lower.contains("\nbcc:"));
        assert!(text.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(text.contains("filename=\"report.txt\""));
    }
}
