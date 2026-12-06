use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use jiff::Timestamp;
use mail_parser::MessageParser;
use mail_render::plain::normalize_preview_snippet;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{OUTBOX_SEND_TIMEOUT, OutboxCommand, OutboxWorkerContext};
use crate::credentials::CredentialSlot;
use crate::domain::{OutboxId, OutboxItem, OutboxState};
use crate::error::CoreError;
use crate::net::SmtpSendRequest;
use crate::service::RefreshSignal;
use crate::store::{CompleteOutboxSend, LocalSentAttachment};
use crate::sync::ingest::PREVIEW_SNIPPET_MAX_CHARS;
use crate::sync::threading::parse_reference_ids;

pub(super) async fn run_outbox_worker(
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
    let mut seen_recipients = HashSet::new();
    let recipients = item
        .to_addrs
        .iter()
        .chain(item.cc_addrs.iter())
        .chain(item.bcc_addrs.iter())
        .filter(|address| seen_recipients.insert(address.to_ascii_lowercase()))
        .cloned()
        .collect();
    let request = SmtpSendRequest {
        account_id: ctx.account_id.clone(),
        host: account.smtp_host.clone(),
        port: account.smtp_port,
        tls_mode: account.smtp_tls_mode,
        username: account.smtp_username.clone(),
        password,
        envelope_from,
        recipients,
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
