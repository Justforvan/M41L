//! Authoritative local draft facade: seeding, idempotent save, Drafts listing, discard,
//! and Copy-Commit-Sweep attachment management.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use jiff::Timestamp;
use mail_render::attachments::sanitize_attachment_filename;

use super::CoreHandle;
use crate::domain::{
    AccountId, AccountSummary, AttachmentId, DraftAttachment, DraftId, DraftKind, DraftListPage,
    DraftListQuery, DraftPrefill, LocalDraft, MessageBodyState, MessageId, SaveDraftRequest,
    StandardFolder, ThreadId,
};
use crate::drafts::{DraftSeed, compose_seed, forward_seed, match_identity, reply_seed};
use crate::error::CoreError;
use crate::store::{
    DraftSeedSource, expected_draft_blob_path, load_account_summary_sync, load_local_draft_sync,
    load_quick_reply_for_thread_sync, load_thread_account_sync,
    load_thread_messages_for_draft_seed_sync, query_draft_list_page_sync,
};

impl CoreHandle {
    /// Creates a new local draft row, seeding reply/forward headers and copying attachments.
    pub async fn create_draft(
        &self,
        draft_id: DraftId,
        requested_account: Option<AccountId>,
        prefill: DraftPrefill,
    ) -> Result<LocalDraft, CoreError> {
        self.create_draft_with_kind(draft_id, requested_account, prefill, DraftKind::Composer)
            .await
    }

    async fn create_draft_with_kind(
        &self,
        draft_id: DraftId,
        requested_account: Option<AccountId>,
        prefill: DraftPrefill,
        draft_kind: DraftKind,
    ) -> Result<LocalDraft, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "create_draft",
                reason: "core_shut_down",
            });
        }

        let (account_id, seed, thread_id, attachment_source) = self
            .build_draft_seed(requested_account.as_ref(), &prefill)
            .await?;
        self.ensure_not_fenced(&account_id)?;

        let existing_id = draft_id.clone();
        let already_exists = self
            .read_pool
            .read("create_draft_exists", move |conn| {
                load_local_draft_sync(conn, &existing_id)
            })
            .await?
            .is_some();
        if already_exists {
            return Err(CoreError::Validation("Draft already exists"));
        }

        let attachments = match attachment_source.as_ref() {
            Some(message_id) => {
                self.prepare_message_attachment_records(&account_id, &draft_id, message_id)
                    .await?
            }
            None => Vec::new(),
        };

        let now = Timestamp::now();
        let draft = LocalDraft {
            draft_id: draft_id.clone(),
            account_id: account_id.clone(),
            thread_id,
            draft_kind,
            sender_identity_id: seed.sender_identity_id,
            to_addrs: seed.to_addrs,
            cc_addrs: seed.cc_addrs,
            bcc_addrs: seed.bcc_addrs,
            subject: seed.subject,
            body_text: seed.body_text,
            in_reply_to: seed.in_reply_to,
            references_header: seed.references_header,
            attachments,
            updated_at: now.to_string(),
            updated_at_ms: now.as_millisecond(),
        };

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            drop(guard);
            self.purge_draft_blobs_best_effort(&account_id, &draft_id)
                .await;
            return Err(CoreError::Runtime {
                op: "create_draft",
                reason: "core_shut_down",
            });
        };
        if self.shut_down.load(Ordering::SeqCst) {
            drop(guard);
            self.purge_draft_blobs_best_effort(&account_id, &draft_id)
                .await;
            return Err(CoreError::Runtime {
                op: "create_draft",
                reason: "core_shut_down",
            });
        }
        let insert_res = store.insert_local_draft(draft.clone()).await;
        drop(guard);

        if let Err(err) = insert_res {
            self.purge_draft_blobs_best_effort(&account_id, &draft_id)
                .await;
            return Err(err);
        }
        Ok(draft)
    }

    /// Returns the thread's QuickReply draft, creating one seeded from the latest received message.
    pub async fn get_or_create_quick_reply_draft(
        &self,
        draft_id: DraftId,
        thread_id: ThreadId,
    ) -> Result<LocalDraft, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "get_or_create_quick_reply_draft",
                reason: "core_shut_down",
            });
        }

        let existing = self
            .read_pool
            .read("get_or_create_quick_reply_draft_exists", {
                let tid = thread_id.clone();
                move |conn| {
                    let account = load_thread_account_sync(conn, &tid)?;
                    match account {
                        Some(account_id) => {
                            load_quick_reply_for_thread_sync(conn, &account_id, &tid)
                        }
                        None => Ok(None),
                    }
                }
            })
            .await?;
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let thread_account = self
            .read_pool
            .read("load_thread_account_for_quick_reply", {
                let tid = thread_id.clone();
                move |conn| load_thread_account_sync(conn, &tid)
            })
            .await?
            .ok_or(CoreError::Validation("Thread not found"))?;
        self.ensure_not_fenced(&thread_account)?;
        let account = self.load_account_summary(&thread_account).await?;
        let messages = self
            .read_pool
            .read("load_thread_for_quick_reply", {
                let acct = thread_account.clone();
                let tid = thread_id.clone();
                move |conn| load_thread_messages_for_draft_seed_sync(conn, &acct, &tid)
            })
            .await?;
        let candidates = dedup_draft_seed_candidates(&messages, false);
        let source = candidates
            .into_iter()
            .find(|msg| {
                !matches!(
                    msg.standard_folder,
                    StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
                )
            })
            .ok_or(CoreError::Validation("No received message"))?;
        let seed = reply_seed(source, &account.sender_identities, false);
        let now = Timestamp::now();
        let draft = LocalDraft {
            draft_id,
            account_id: thread_account,
            thread_id: Some(thread_id),
            draft_kind: DraftKind::QuickReply,
            sender_identity_id: seed.sender_identity_id,
            to_addrs: seed.to_addrs,
            cc_addrs: seed.cc_addrs,
            bcc_addrs: seed.bcc_addrs,
            subject: seed.subject,
            body_text: seed.body_text,
            in_reply_to: seed.in_reply_to,
            references_header: seed.references_header,
            attachments: Vec::new(),
            updated_at: now.to_string(),
            updated_at_ms: now.as_millisecond(),
        };

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "get_or_create_quick_reply_draft",
                reason: "core_shut_down",
            });
        };
        store.get_or_create_local_quick_reply_draft(draft).await
    }

    /// Promotes one QuickReply row to Composer without moving headers or attachments.
    pub async fn promote_quick_reply_to_composer(
        &self,
        draft_id: &DraftId,
    ) -> Result<LocalDraft, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "promote_quick_reply_to_composer",
                reason: "core_shut_down",
            });
        }
        let draft = self
            .load_draft(draft_id)
            .await?
            .ok_or(CoreError::Validation("Draft not found"))?;
        self.ensure_not_fenced(&draft.account_id)?;

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "promote_quick_reply_to_composer",
                reason: "core_shut_down",
            });
        };
        store.promote_quick_reply_to_composer(draft_id).await
    }

    /// Idempotently saves mutable draft fields, rejecting an account mismatch.
    pub async fn save_draft(&self, req: SaveDraftRequest) -> Result<LocalDraft, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "save_draft",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(&req.account_id)?;

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "save_draft",
                reason: "core_shut_down",
            });
        };
        store.save_local_draft(req).await
    }

    /// Loads one draft and recomputes attachment availability from local blob paths.
    pub async fn load_draft(&self, draft_id: &DraftId) -> Result<Option<LocalDraft>, CoreError> {
        let id = draft_id.clone();
        let draft = self
            .read_pool
            .read("load_draft", move |conn| load_local_draft_sync(conn, &id))
            .await?;

        let Some(mut draft) = draft else {
            return Ok(None);
        };
        let paths = self.paths.clone();
        let account = draft.account_id.clone();
        let id = draft.draft_id.clone();
        let attachment_ids: Vec<AttachmentId> = draft
            .attachments
            .iter()
            .map(|att| att.attachment_id.clone())
            .collect();
        let availability = tokio::task::spawn_blocking(move || {
            attachment_ids
                .into_iter()
                .map(|attachment_id| paths.draft_blob_exists(&account, &id, &attachment_id))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "load_draft",
            reason: "blob_check_task_panicked",
        })?;
        for (att, available) in draft.attachments.iter_mut().zip(availability) {
            att.blob_available = available;
        }
        Ok(Some(draft))
    }

    /// Lists local drafts for the Drafts folder page strictly on `ReadPool`.
    pub async fn list_drafts(&self, query: DraftListQuery) -> Result<DraftListPage, CoreError> {
        self.read_pool
            .read("list_drafts", move |conn| {
                query_draft_list_page_sync(conn, &query)
            })
            .await
    }

    /// Discards a draft idempotently and purges `draft_blobs/<account>/<draft>/` after commit.
    pub async fn discard_draft(&self, draft_id: &DraftId) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "discard_draft",
                reason: "core_shut_down",
            });
        }
        let id = draft_id.clone();
        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "discard_draft",
                reason: "core_shut_down",
            });
        };
        let account = store.delete_local_draft(&id).await?;
        drop(guard);

        if let Some(account) = account {
            self.purge_draft_blobs_best_effort(&account, draft_id).await;
        }
        Ok(())
    }

    /// Copies a picked local file into `draft_blobs/` and appends its record.
    pub async fn add_draft_attachment_from_path(
        &self,
        draft_id: &DraftId,
        source: PathBuf,
    ) -> Result<DraftAttachment, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "add_draft_attachment_from_path",
                reason: "core_shut_down",
            });
        }
        let draft = self
            .load_draft(draft_id)
            .await?
            .ok_or(CoreError::Validation("Draft not found"))?;
        self.ensure_not_fenced(&draft.account_id)?;

        let filename = source
            .file_name()
            .and_then(|name| name.to_str())
            .map(sanitize_attachment_filename)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| String::from("attachment.bin"));
        let attachment_id = AttachmentId::new_v7();
        let account = draft.account_id.clone();
        let id = draft.draft_id.clone();
        let att_for_copy = attachment_id.clone();
        let source_for_copy = source.clone();
        let paths = self.paths.clone();
        let attachment_count = draft.attachments.len() + 1;
        let (_, size_bytes) = tokio::task::spawn_blocking(move || {
            let size_bytes = std::fs::metadata(&source_for_copy)
                .map_err(|err| CoreError::from_io("add_draft_attachment_from_path", &err))?
                .len();
            super::outbox::check_outbound_attachment_caps(attachment_count, size_bytes)?;
            paths.copy_draft_blob_from_path(&account, &id, &att_for_copy, &source_for_copy)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "add_draft_attachment_from_path",
            reason: "copy_task_panicked",
        })??;

        let mime_type = mime_type_for_filename(&filename);
        let attachment = DraftAttachment {
            attachment_id: attachment_id.clone(),
            filename,
            mime_type,
            size_bytes,
            blob_path: expected_draft_blob_path(&draft.account_id, draft_id, &attachment_id),
            blob_available: true,
        };

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            drop(guard);
            self.remove_draft_blob_file(&draft.account_id, draft_id, &attachment_id)
                .await;
            return Err(CoreError::Runtime {
                op: "add_draft_attachment_from_path",
                reason: "core_shut_down",
            });
        };
        let append_res = store
            .append_local_draft_attachment(draft_id, &draft.account_id, attachment.clone())
            .await;
        drop(guard);

        if append_res.is_err() {
            self.remove_draft_blob_file(&draft.account_id, draft_id, &attachment_id)
                .await;
        }
        append_res?;
        Ok(attachment)
    }

    /// Copies every non-inline attachment of `message_id` into the draft blob store.
    pub async fn add_draft_attachments_from_message(
        &self,
        draft_id: &DraftId,
        account_id: &AccountId,
        message_id: &MessageId,
    ) -> Result<Vec<DraftAttachment>, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "add_draft_attachments_from_message",
                reason: "core_shut_down",
            });
        }
        let draft = self
            .load_draft(draft_id)
            .await?
            .ok_or(CoreError::Validation("Draft not found"))?;
        if &draft.account_id != account_id {
            return Err(CoreError::Validation("Draft account mismatch"));
        }
        self.ensure_not_fenced(account_id)?;

        let attachments = self
            .prepare_message_attachment_records(account_id, draft_id, message_id)
            .await?;
        if draft.attachments.len() + attachments.len() > super::outbox::MAX_OUTBOUND_ATTACHMENTS {
            for att in &attachments {
                self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                    .await;
            }
            return Err(CoreError::Validation("Too many attachments"));
        }

        let mut appended = Vec::new();
        let mut first_err = None;
        {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                drop(guard);
                for att in &attachments {
                    self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                        .await;
                }
                return Err(CoreError::Runtime {
                    op: "add_draft_attachments_from_message",
                    reason: "core_shut_down",
                });
            };
            for attachment in &attachments {
                match store
                    .append_local_draft_attachment(draft_id, account_id, attachment.clone())
                    .await
                {
                    Ok(_) => appended.push(attachment.clone()),
                    Err(err) => {
                        for att in &appended {
                            let _ = store
                                .remove_local_draft_attachment(
                                    draft_id,
                                    account_id,
                                    &att.attachment_id,
                                )
                                .await;
                        }
                        first_err = Some(err);
                        break;
                    }
                }
            }
        }

        if let Some(err) = first_err {
            for att in &attachments {
                self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                    .await;
            }
            return Err(err);
        }
        Ok(appended)
    }

    /// Removes one attachment record and its blob file.
    pub async fn remove_draft_attachment(
        &self,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
    ) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "remove_draft_attachment",
                reason: "core_shut_down",
            });
        }
        let draft = self
            .load_draft(draft_id)
            .await?
            .ok_or(CoreError::Validation("Draft not found"))?;
        self.ensure_not_fenced(&draft.account_id)?;

        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Err(CoreError::Runtime {
                op: "remove_draft_attachment",
                reason: "core_shut_down",
            });
        };
        store
            .remove_local_draft_attachment(draft_id, &draft.account_id, attachment_id)
            .await?;
        drop(guard);

        self.remove_draft_blob_file(&draft.account_id, draft_id, attachment_id)
            .await;
        Ok(())
    }

    async fn build_draft_seed(
        &self,
        requested_account: Option<&AccountId>,
        prefill: &DraftPrefill,
    ) -> Result<(AccountId, DraftSeed, Option<ThreadId>, Option<MessageId>), CoreError> {
        match prefill {
            DraftPrefill::Compose => {
                let account_id = self.resolve_account_id(requested_account).await?;
                let account = self.load_account_summary(&account_id).await?;
                let seed = compose_seed(&account.sender_identities);
                Ok((account_id, seed, None, None))
            }
            DraftPrefill::Mailto {
                to_addrs,
                cc_addrs,
                bcc_addrs,
                subject,
                body_text,
            } => {
                let account_id = self.resolve_account_id(requested_account).await?;
                let account = self.load_account_summary(&account_id).await?;
                let mut seed = compose_seed(&account.sender_identities);
                seed.sender_identity_id =
                    match_identity(&account.sender_identities, to_addrs, None);
                seed.to_addrs = to_addrs.clone();
                seed.cc_addrs = cc_addrs.clone();
                seed.bcc_addrs = bcc_addrs.clone();
                seed.subject = subject.clone();
                seed.body_text = body_text.clone();
                Ok((account_id, seed, None, None))
            }
            DraftPrefill::Reply {
                thread_id,
                source_message_id,
            }
            | DraftPrefill::ReplyAll {
                thread_id,
                source_message_id,
            }
            | DraftPrefill::Forward {
                thread_id,
                source_message_id,
            } => {
                let thread_account = self
                    .read_pool
                    .read("load_thread_account_for_draft", {
                        let tid = thread_id.clone();
                        move |conn| load_thread_account_sync(conn, &tid)
                    })
                    .await?
                    .ok_or(CoreError::Validation("Thread not found"))?;
                if let Some(requested) = requested_account
                    && requested != &thread_account
                {
                    return Err(CoreError::Validation("Thread account mismatch"));
                }
                let account = self.load_account_summary(&thread_account).await?;
                let messages = self
                    .read_pool
                    .read("load_thread_for_draft", {
                        let acct = thread_account.clone();
                        let tid = thread_id.clone();
                        move |conn| load_thread_messages_for_draft_seed_sync(conn, &acct, &tid)
                    })
                    .await?;
                let source = select_draft_source(
                    &messages,
                    source_message_id.as_ref(),
                    matches!(prefill, DraftPrefill::Forward { .. }),
                )
                .ok_or(CoreError::Validation("Message not found"))?;

                let seed = match prefill {
                    DraftPrefill::Reply { .. } => {
                        reply_seed(source, &account.sender_identities, false)
                    }
                    DraftPrefill::ReplyAll { .. } => {
                        reply_seed(source, &account.sender_identities, true)
                    }
                    DraftPrefill::Forward { .. } => {
                        forward_seed(source, &account.sender_identities)
                    }
                    _ => unreachable!(),
                };
                let attachment_source = matches!(prefill, DraftPrefill::Forward { .. })
                    .then(|| source.message_id.clone());
                Ok((
                    thread_account,
                    seed,
                    Some(thread_id.clone()),
                    attachment_source,
                ))
            }
        }
    }

    async fn resolve_account_id(
        &self,
        requested: Option<&AccountId>,
    ) -> Result<AccountId, CoreError> {
        if let Some(id) = requested {
            return Ok(id.clone());
        }
        let snapshot = self.snapshot().await?;
        snapshot
            .settings
            .default_account_id
            .filter(|id| snapshot.accounts.iter().any(|acct| &acct.account_id == id))
            .or_else(|| {
                snapshot
                    .accounts
                    .first()
                    .map(|acct| acct.account_id.clone())
            })
            .ok_or(CoreError::Validation("No account available"))
    }

    pub(super) async fn load_account_summary(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountSummary, CoreError> {
        let acct = account_id.clone();
        self.read_pool
            .read("load_account_for_draft", move |conn| {
                load_account_summary_sync(conn, &acct)
            })
            .await?
            .ok_or(CoreError::Validation("Account not found"))
    }

    async fn prepare_message_attachment_records(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        message_id: &MessageId,
    ) -> Result<Vec<DraftAttachment>, CoreError> {
        let acct = account_id.clone();
        let mid = message_id.clone();
        let targets = self
            .read_pool
            .read("draft_attachment_targets", move |conn| {
                crate::store::load_attachment_fetch_targets_for_message_sync(conn, &acct, &mid)
            })
            .await?;

        let mut records: Vec<DraftAttachment> = Vec::with_capacity(targets.len());
        for target in targets {
            let bytes = match self.ensure_attachment_cached(&target).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    for att in &records {
                        self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                            .await;
                    }
                    return Err(match err {
                        // A paused/missing worker means the attachment cannot be fetched now.
                        CoreError::Validation("Account worker not running") => {
                            CoreError::AttachmentUnavailableOffline
                        }
                        other => other,
                    });
                }
            };
            let attachment_id = AttachmentId::new_v7();
            let filename = sanitize_attachment_filename(&target.filename);
            let mime_type = if target.mime_type.trim().is_empty() {
                String::from("application/octet-stream")
            } else {
                target.mime_type.clone()
            };
            let size_bytes = bytes.len() as u64;
            if let Err(err) =
                super::outbox::check_outbound_attachment_caps(records.len() + 1, size_bytes)
            {
                for att in &records {
                    self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                        .await;
                }
                return Err(err);
            }
            let paths = self.paths.clone();
            let acct = account_id.clone();
            let did = draft_id.clone();
            let att = attachment_id.clone();
            let write_res = match tokio::task::spawn_blocking(move || {
                paths.write_draft_blob_atomic(&acct, &did, &att, &bytes)
            })
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    for att in &records {
                        self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                            .await;
                    }
                    return Err(CoreError::Runtime {
                        op: "draft_attachment_write",
                        reason: "blob_task_panicked",
                    });
                }
            };
            if let Err(err) = write_res {
                for att in &records {
                    self.remove_draft_blob_file(account_id, draft_id, &att.attachment_id)
                        .await;
                }
                return Err(err);
            }

            records.push(DraftAttachment {
                attachment_id: attachment_id.clone(),
                filename,
                mime_type,
                size_bytes,
                blob_path: expected_draft_blob_path(account_id, draft_id, &attachment_id),
                blob_available: true,
            });
        }
        Ok(records)
    }

    pub(super) async fn purge_draft_blobs_best_effort(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
    ) {
        let paths = self.paths.clone();
        let acct = account_id.clone();
        let did = draft_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(err) = paths.purge_draft_blobs(&acct, &did) {
                tracing::warn!(
                    target: "mail_core::drafts",
                    account_id = %acct,
                    draft_id = %did,
                    error = %err,
                    "draft_blob_cleanup_failed"
                );
            }
        })
        .await;
    }

    async fn remove_draft_blob_file(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
    ) {
        let paths = self.paths.clone();
        let acct = account_id.clone();
        let did = draft_id.clone();
        let att = attachment_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let path = paths.draft_blob_path(&acct, &did, &att);
            let _ = std::fs::remove_file(path);
        })
        .await;
    }
}

fn mime_type_for_filename(filename: &str) -> String {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("pdf") => String::from("application/pdf"),
        Some("txt") => String::from("text/plain"),
        Some("csv") => String::from("text/csv"),
        Some("png") => String::from("image/png"),
        Some("jpg" | "jpeg") => String::from("image/jpeg"),
        Some("gif") => String::from("image/gif"),
        Some("webp") => String::from("image/webp"),
        Some("bmp") => String::from("image/bmp"),
        Some("mp3") => String::from("audio/mpeg"),
        Some("wav") => String::from("audio/wav"),
        Some("mp4") => String::from("video/mp4"),
        _ => String::from("application/octet-stream"),
    }
}

fn dedup_draft_seed_candidates<'a>(
    messages: &'a [DraftSeedSource],
    forward: bool,
) -> Vec<&'a DraftSeedSource> {
    let mut slots: Vec<Vec<&'a DraftSeedSource>> = Vec::with_capacity(messages.len());
    let mut key_to_slot: HashMap<String, usize> = HashMap::new();

    for msg in messages {
        let key = msg
            .rfc_message_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_ascii_lowercase);
        if let Some(key) = key {
            if let Some(&idx) = key_to_slot.get(&key) {
                slots[idx].push(msg);
            } else {
                let idx = slots.len();
                key_to_slot.insert(key, idx);
                slots.push(vec![msg]);
            }
        } else {
            slots.push(vec![msg]);
        }
    }

    slots
        .into_iter()
        .filter_map(|group| {
            let has_sent = group
                .iter()
                .any(|m| m.standard_folder == StandardFolder::Sent);
            group
                .into_iter()
                .min_by_key(|m| draft_candidate_rank(m, has_sent, forward))
        })
        .collect()
}

fn draft_candidate_rank(
    msg: &DraftSeedSource,
    has_sent: bool,
    forward: bool,
) -> (u8, bool, u8, bool, &str) {
    let primary_tier = if forward {
        match msg.standard_folder {
            StandardFolder::Inbox | StandardFolder::Sent | StandardFolder::Archive => 0,
            StandardFolder::Drafts => 1,
            StandardFolder::Trash => 2,
            StandardFolder::Junk => 3,
        }
    } else if has_sent {
        match msg.standard_folder {
            StandardFolder::Inbox => 0,
            StandardFolder::Sent => 1,
            StandardFolder::Archive => 2,
            StandardFolder::Drafts => 3,
            StandardFolder::Trash => 4,
            StandardFolder::Junk => 5,
        }
    } else {
        match msg.standard_folder {
            StandardFolder::Inbox | StandardFolder::Archive => 0,
            StandardFolder::Drafts => 1,
            StandardFolder::Trash => 2,
            StandardFolder::Junk => 3,
            StandardFolder::Sent => 0,
        }
    };
    let is_headers_only = msg.body_state != MessageBodyState::Cached;
    let folder_tiebreak = match msg.standard_folder {
        StandardFolder::Inbox => 0,
        StandardFolder::Sent => 1,
        StandardFolder::Archive => 2,
        StandardFolder::Drafts => 3,
        StandardFolder::Trash => 4,
        StandardFolder::Junk => 5,
    };
    (
        primary_tier,
        is_headers_only,
        folder_tiebreak,
        !msg.has_uid,
        msg.message_id.as_str(),
    )
}

fn select_draft_source<'a>(
    messages: &'a [DraftSeedSource],
    source_message_id: Option<&MessageId>,
    forward: bool,
) -> Option<&'a DraftSeedSource> {
    if let Some(id) = source_message_id {
        return messages.iter().find(|msg| &msg.message_id == id);
    }
    let candidates = dedup_draft_seed_candidates(messages, forward);
    if forward {
        return candidates
            .iter()
            .copied()
            .find(|msg| {
                !matches!(
                    msg.standard_folder,
                    StandardFolder::Trash | StandardFolder::Junk
                )
            })
            .or_else(|| candidates.first().copied());
    }
    candidates
        .iter()
        .copied()
        .find(|msg| {
            !matches!(
                msg.standard_folder,
                StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
            )
        })
        .or_else(|| {
            candidates.iter().copied().find(|msg| {
                !matches!(
                    msg.standard_folder,
                    StandardFolder::Trash | StandardFolder::Junk
                )
            })
        })
        .or_else(|| candidates.first().copied())
}
