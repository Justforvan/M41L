use std::sync::atomic::Ordering;

use jiff::Timestamp;
use mail_parser::MessageParser;
use uuid::Uuid;

use super::eml::{build_canonical_eml, check_outbound_attachment_caps};
use crate::domain::{
    AccountId, AccountSummary, DraftAttachment, DraftId, DraftKind, LocalDraft, OutboxAttachment,
    OutboxId, OutboxItem, OutboxState, SaveDraftRequest, SenderIdentity, SenderIdentityId,
};
use crate::error::CoreError;
use crate::service::{CoreHandle, RefreshSignal};
use crate::store::{
    expected_draft_blob_path, expected_outbox_attachment_path, expected_outbox_eml_path,
};
use crate::sync::threading::parse_reference_ids;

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
        if item.state == OutboxState::Uncertain
            && item.error_class.as_deref() == Some("local_persist_failed")
        {
            return Err(CoreError::Validation("Outbox item needs Edit or Discard"));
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
                    .cas_outbox_state(
                        &item.account_id,
                        outbox_id,
                        OutboxState::Sending,
                        item.state,
                    )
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
                            Some(bytes) => {
                                check_outbound_attachment_caps(out.len() + 1, bytes.len() as u64)?;
                                out.push((attachment, bytes));
                            }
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
            .map(|(_, domain)| domain.trim().to_ascii_lowercase())
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| String::from("localhost"));
        let rfc_message_id = format!("{}@{}", Uuid::new_v4(), domain);
        let eml = {
            let from_display_name = identity.display_name.clone();
            let from_email = identity.email_address.clone();
            let to_addrs = recipients.to.clone();
            let cc_addrs = recipients.cc.clone();
            let bcc_addrs = recipients.bcc.clone();
            let subject = req.subject.clone();
            let body_text = req.body_text.clone();
            let rfc_message_id = rfc_message_id.clone();
            let in_reply_to = draft.in_reply_to.clone();
            let references_header = draft.references_header.clone();
            let attachments = attachment_bytes.clone();
            tokio::task::spawn_blocking(move || {
                build_canonical_eml(
                    &from_display_name,
                    &from_email,
                    &to_addrs,
                    &cc_addrs,
                    &bcc_addrs,
                    &subject,
                    &body_text,
                    &rfc_message_id,
                    in_reply_to.as_deref(),
                    references_header.as_deref(),
                    &attachments,
                )
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "send_draft",
                reason: "eml_build_task_panicked",
            })??
        };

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

        if self.shut_down.load(Ordering::SeqCst) || self.ensure_not_fenced(&req.account_id).is_err()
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
