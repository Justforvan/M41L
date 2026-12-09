//! Single sync cycle execution: folder discovery, windowed fetch, and blob-safe ingestion.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use jiff::Timestamp;
use tokio::sync::OwnedSemaphorePermit;

use super::{FULL_FETCH_CHUNK, HEADER_FETCH_CHUNK, WorkerContext, format_imap_since_date};
use crate::credentials::CredentialSlot;
use crate::domain::{AccountSummary, MessageId, OutboxId, SyncInterval};
use crate::error::CoreError;
use crate::net::{ConnectionParams, ImapSyncSession};
use crate::ports::NewMailToast;
use crate::service::{CoreEvent, RefreshSignal};
use crate::sync::ingest::{
    BodyState, MAX_CACHED_MESSAGE_BYTES, ParsedMessage, RawImapMessage, SYNC_WINDOW_MS,
    parse_imap_message,
};
use crate::sync::notify::{NotificationGate, NotificationSettings};

pub(super) struct SyncCycleResult {
    pub(super) initial_sync_completed: bool,
    pub(super) idle_session: Option<(Box<dyn ImapSyncSession>, OwnedSemaphorePermit)>,
    pub(super) rebound_pending_ops: bool,
}

pub(super) async fn execute_sync_cycle(
    ctx: &WorkerContext,
    summary: &AccountSummary,
) -> Result<SyncCycleResult, CoreError> {
    // 1. Serialize keyring read under `keyring_edit_lock` (race-free cancellation via AtomicBool + pinned Notify)
    //    so background sync never observes torn passwords and shutdown/removal never deadlocks.
    let imap_password = {
        let _edit_guard = loop {
            let notified = ctx.interrupt.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ctx.cancelled.load(Ordering::SeqCst) {
                return Err(CoreError::Runtime {
                    op: "sync_load_credentials",
                    reason: "cancelled",
                });
            }
            tokio::select! {
                guard = ctx.keyring_edit_lock.lock() => break guard,
                _ = &mut notified => {
                    if ctx.cancelled.load(Ordering::SeqCst) {
                        return Err(CoreError::Runtime {
                            op: "sync_load_credentials",
                            reason: "cancelled",
                        });
                    }
                    // Ignore non-cancellation wakeups (e.g. ManualSync/ReloadConfig permits) and keep waiting for lock.
                }
            }
        };
        if ctx.cancelled.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "sync_load_credentials",
                reason: "cancelled",
            });
        }
        let creds = Arc::clone(&ctx.credentials);
        let acct_for_cred = ctx.account_id.clone();
        tokio::task::spawn_blocking(move || creds.get(&acct_for_cred, CredentialSlot::ImapPass))
            .await
            .map_err(|_| CoreError::Runtime {
                op: "sync_load_credentials",
                reason: "keyring_task_panicked",
            })??
    };

    let params = ConnectionParams {
        host: summary.imap_host.clone(),
        port: summary.imap_port,
        tls_mode: summary.imap_tls_mode,
        username: summary.imap_username.clone(),
        password: imap_password,
    };

    // 2. Acquire 1 background socket permit (<= 2 background sockets total per account).
    let permit = Arc::clone(&ctx.bg_sockets)
        .acquire_owned()
        .await
        .map_err(|_| CoreError::Runtime {
            op: "sync_acquire_socket",
            reason: "socket_semaphore_closed",
        })?;

    let mut session = ctx.imap.open_sync_session(&params).await?;

    // 3. Discover remote mailboxes and atomically resolve + persist folder_mappings
    //    (ManualOverride > SpecialUse > PresetFallback) inside one BEGIN IMMEDIATE transaction.
    let discovered = session.list_mailboxes().await?;
    if ctx.cancelled.load(Ordering::SeqCst) {
        let _ = session.logout().await;
        return Err(CoreError::Runtime {
            op: "sync_cycle",
            reason: "cancelled",
        });
    }

    let cursors = {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => {
                store
                    .persist_folder_discovery(&ctx.account_id, summary.provider_kind, discovered)
                    .await?
            }
            None => {
                return Err(CoreError::Runtime {
                    op: "sync_persist_folders",
                    reason: "core_shut_down",
                });
            }
        }
    };

    // 3b. Replay durable offline triage ops in `op_seq` order before fetching so local rows are
    //     rebound to confirmed remote coordinates first. Transport errors abort the cycle.
    let replay = super::replay::replay_pending_ops(ctx, session.as_mut(), &cursors).await?;

    let now_ms = Timestamp::now().as_millisecond();
    let since_imap = format_imap_since_date(now_ms.saturating_sub(SYNC_WINDOW_MS));
    let mut any_changes = replay.local_changed;
    let mut inbox_synced = false;
    let mut rebound_pending_ops = false;
    let mut any_folder_skipped = false;
    let mut prune_targets: Vec<(String, u32, HashSet<u32>)> = Vec::new();
    let mut reset_targets: Vec<(crate::domain::StandardFolder, String, u32, Option<u32>)> =
        Vec::new();

    // Read mute flags once per cycle so a preference change takes effect without a restart.
    let notification_gate = {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => match store.notification_state(&ctx.account_id).await {
                Ok(settings) => settings.gate(),
                Err(err) => {
                    tracing::warn!(
                        target: "mail_core::sync",
                        account_id = %ctx.account_id,
                        error = %err,
                        "notification_state_read_failed"
                    );
                    NotificationSettings::SUPPRESSED.gate()
                }
            },
            None => NotificationSettings::SUPPRESSED.gate(),
        }
    };

    // 4. Sync each of the five resolved Standard Folders (never remote Drafts).
    for cursor in &cursors {
        if ctx.cancelled.load(Ordering::SeqCst) {
            let _ = session.logout().await;
            return Err(CoreError::Runtime {
                op: "sync_cycle",
                reason: "cancelled",
            });
        }
        let selected = match session.select_mailbox(&cursor.remote_folder_name).await {
            Ok(sel) => sel,
            Err(err) => {
                let is_skippable_missing_folder = cursor.standard_folder
                    != crate::domain::StandardFolder::Inbox
                    && matches!(
                        &err,
                        CoreError::ConnectionFailed {
                            reason: "folder_not_found" | "imap_select_failed",
                            ..
                        }
                    );
                if !is_skippable_missing_folder {
                    return Err(err);
                }
                tracing::warn!(
                    target: "mail_core::sync",
                    account_id = %ctx.account_id,
                    folder = cursor.standard_folder.as_db_str(),
                    error = %err,
                    "sync_select_folder_failed"
                );
                any_folder_skipped = true;
                continue;
            }
        };

        let uidvalidity_changed =
            cursor.uidvalidity.is_some() && cursor.uidvalidity != Some(selected.uidvalidity);
        let notify = notification_gate
            .allows(cursor.standard_folder, uidvalidity_changed)
            .then_some(notification_gate);
        let all_uids = session.uid_search_all().await?;
        let guard2_triggered = all_uids.is_empty() && selected.exists > 0;
        if guard2_triggered {
            tracing::warn!(
                target: "mail_core::sync",
                account_id = %ctx.account_id,
                folder = cursor.standard_folder.as_db_str(),
                exists = selected.exists,
                "sync_guard2_empty_search_skipped"
            );
            any_folder_skipped = true;
            continue;
        }
        if uidvalidity_changed {
            let deleted = {
                let guard = ctx.store.lock().await;
                match guard.as_ref() {
                    Some(store) => {
                        let _ = store
                            .cancel_stale_epoch_ops(
                                &ctx.account_id,
                                &cursor.remote_folder_name,
                                selected.uidvalidity,
                            )
                            .await?;
                        store
                            .detach_stale_epoch_messages_for_uidvalidity_reset(
                                &ctx.account_id,
                                &cursor.remote_folder_name,
                                selected.uidvalidity,
                            )
                            .await?
                    }
                    None => Vec::new(),
                }
            };
            purge_blob_dirs(ctx, deleted).await;
            any_changes = true;
        }

        let recent_set: HashSet<u32> = session
            .uid_search_since(&since_imap)
            .await?
            .into_iter()
            .collect();

        let last_uid_cutoff =
            if !uidvalidity_changed && cursor.uidvalidity == Some(selected.uidvalidity) {
                cursor.last_synced_uid.unwrap_or(0)
            } else {
                0
            };

        let new_uids: Vec<u32> = all_uids
            .iter()
            .copied()
            .filter(|&uid| uid > last_uid_cutoff)
            .collect();

        let max_seen_uid = if uidvalidity_changed || cursor.uidvalidity.is_none() {
            new_uids.iter().copied().max()
        } else {
            new_uids.iter().copied().max().or(cursor.last_synced_uid)
        };

        let mut recent_new = Vec::new();
        let mut older_new = Vec::new();
        for uid in new_uids {
            if recent_set.contains(&uid) {
                recent_new.push(uid);
            } else {
                older_new.push(uid);
            }
        }

        // 4a. Recent (<90d) messages: inspect headers/size first so >25MB messages stay HeadersOnly.
        for chunk in recent_new.chunks(HEADER_FETCH_CHUNK) {
            if ctx.cancelled.load(Ordering::SeqCst) {
                let _ = session.logout().await;
                return Err(CoreError::Runtime {
                    op: "sync_cycle",
                    reason: "cancelled",
                });
            }
            let headers = session.uid_fetch_headers(chunk).await?;
            let mut full_fetch_uids = Vec::new();
            let mut oversized_parsed = Vec::new();

            for hdr in headers {
                if hdr.size_bytes <= MAX_CACHED_MESSAGE_BYTES {
                    full_fetch_uids.push(hdr.uid);
                } else {
                    let raw = RawImapMessage {
                        standard_folder: cursor.standard_folder,
                        remote_folder_name: cursor.remote_folder_name.clone(),
                        uidvalidity: selected.uidvalidity,
                        uid: hdr.uid,
                        internal_date_ms: hdr.internal_date_ms,
                        size_bytes: hdr.size_bytes,
                        is_unread: hdr.is_unread,
                        is_starred: hdr.is_starred,
                        bodystructure_json: hdr.bodystructure_json,
                        raw_bytes: hdr.header_bytes,
                        header_only: true,
                    };
                    oversized_parsed.push(parse_imap_message(&raw, now_ms));
                }
            }

            if !oversized_parsed.is_empty() {
                rebound_pending_ops |=
                    ingest_batch_with_blobs(ctx, oversized_parsed, notify).await?;
                any_changes = true;
            }

            for full_chunk in full_fetch_uids.chunks(FULL_FETCH_CHUNK) {
                if ctx.cancelled.load(Ordering::SeqCst) {
                    let _ = session.logout().await;
                    return Err(CoreError::Runtime {
                        op: "sync_cycle",
                        reason: "cancelled",
                    });
                }
                let full_msgs = session.uid_fetch_rfc822(full_chunk).await?;
                let parsed: Vec<ParsedMessage> = full_msgs
                    .into_iter()
                    .map(|m| {
                        let raw = RawImapMessage {
                            standard_folder: cursor.standard_folder,
                            remote_folder_name: cursor.remote_folder_name.clone(),
                            uidvalidity: selected.uidvalidity,
                            uid: m.uid,
                            internal_date_ms: m.internal_date_ms,
                            size_bytes: m.size_bytes,
                            is_unread: m.is_unread,
                            is_starred: m.is_starred,
                            bodystructure_json: m.bodystructure_json,
                            raw_bytes: m.rfc822_bytes,
                            header_only: false,
                        };
                        parse_imap_message(&raw, now_ms)
                    })
                    .collect();
                if !parsed.is_empty() {
                    rebound_pending_ops |= ingest_batch_with_blobs(ctx, parsed, notify).await?;
                    any_changes = true;
                }
            }
        }

        // 4b. Older (>90d) messages: headers + BODYSTRUCTURE + threading headers only.
        for chunk in older_new.chunks(HEADER_FETCH_CHUNK) {
            if ctx.cancelled.load(Ordering::SeqCst) {
                let _ = session.logout().await;
                return Err(CoreError::Runtime {
                    op: "sync_cycle",
                    reason: "cancelled",
                });
            }
            let headers = session.uid_fetch_headers(chunk).await?;
            let parsed: Vec<ParsedMessage> = headers
                .into_iter()
                .map(|hdr| {
                    let raw = RawImapMessage {
                        standard_folder: cursor.standard_folder,
                        remote_folder_name: cursor.remote_folder_name.clone(),
                        uidvalidity: selected.uidvalidity,
                        uid: hdr.uid,
                        internal_date_ms: hdr.internal_date_ms,
                        size_bytes: hdr.size_bytes,
                        is_unread: hdr.is_unread,
                        is_starred: hdr.is_starred,
                        bodystructure_json: hdr.bodystructure_json,
                        raw_bytes: hdr.header_bytes,
                        header_only: true,
                    };
                    parse_imap_message(&raw, now_ms)
                })
                .collect();
            if !parsed.is_empty() {
                rebound_pending_ops |= ingest_batch_with_blobs(ctx, parsed, notify).await?;
                any_changes = true;
            }
        }

        // 4c. Defer UIDVALIDITY-reset detached purge and cursor update to Step 4e so later
        //     folders ingest remote moves into the detached thread before cleanup.
        if uidvalidity_changed {
            reset_targets.push((
                cursor.standard_folder,
                cursor.remote_folder_name.clone(),
                selected.uidvalidity,
                max_seen_uid,
            ));
        } else {
            // 4d. Persist non-reset folder cursor.
            let guard = ctx.store.lock().await;
            if let Some(store) = guard.as_ref() {
                store
                    .update_folder_sync_cursor(
                        &ctx.account_id,
                        cursor.standard_folder,
                        selected.uidvalidity,
                        max_seen_uid,
                        false,
                    )
                    .await?;
            }
            prune_targets.push((
                cursor.remote_folder_name.clone(),
                selected.uidvalidity,
                all_uids.into_iter().collect(),
            ));
        }
        if cursor.standard_folder == crate::domain::StandardFolder::Inbox {
            inbox_synced = true;
        }
    }

    // 4e. Post-loop reset-detached purge, reset-folder cursor updates, and vanished-UID pruning:
    //     runs only after every mapped folder fetched without skipping so remote moves
    //     (e.g. INBOX -> Archive) preserve `thread_id` and `local_drafts`.
    if !any_folder_skipped {
        for (standard_folder, remote_folder_name, uidvalidity, max_seen_uid) in reset_targets {
            if ctx.cancelled.load(Ordering::SeqCst) {
                let _ = session.logout().await;
                return Err(CoreError::Runtime {
                    op: "sync_cycle",
                    reason: "cancelled",
                });
            }
            let purged = {
                let guard = ctx.store.lock().await;
                match guard.as_ref() {
                    Some(store) => {
                        store
                            .finalize_uidvalidity_reset(
                                &ctx.account_id,
                                standard_folder,
                                &remote_folder_name,
                                uidvalidity,
                                max_seen_uid,
                            )
                            .await?
                    }
                    None => Vec::new(),
                }
            };
            if !purged.is_empty() {
                purge_blob_dirs(ctx, purged).await;
                any_changes = true;
            }
        }
        for (remote_folder_name, uidvalidity, live_uids) in prune_targets {
            if ctx.cancelled.load(Ordering::SeqCst) {
                let _ = session.logout().await;
                return Err(CoreError::Runtime {
                    op: "sync_cycle",
                    reason: "cancelled",
                });
            }
            let pruned = {
                let guard = ctx.store.lock().await;
                match guard.as_ref() {
                    Some(store) => {
                        store
                            .prune_vanished_folder_messages(
                                &ctx.account_id,
                                &remote_folder_name,
                                uidvalidity,
                                &live_uids,
                            )
                            .await?
                    }
                    None => Vec::new(),
                }
            };
            if !pruned.is_empty() {
                purge_blob_dirs(ctx, pruned).await;
                any_changes = true;
            }
        }
    }

    // 5. Mark initial_sync_completed only when Inbox succeeded, and emit lossless InitialSyncCompleted once.
    let (transitioned_initial, initial_sync_completed) = if inbox_synced {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => (
                store.mark_initial_sync_completed(&ctx.account_id).await?,
                true,
            ),
            None => (false, false),
        }
    } else {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => (
                false,
                store.is_initial_sync_completed(&ctx.account_id).await?,
            ),
            None => (false, false),
        }
    };
    if transitioned_initial {
        let _ = ctx
            .control_tx
            .send(CoreEvent::InitialSyncCompleted(ctx.account_id.clone()));
    }
    if any_changes || transitioned_initial {
        let _ = ctx
            .refresh_tx
            .send(RefreshSignal::MailboxUpdated(ctx.account_id.clone()));
        let _ = ctx.refresh_tx.send(RefreshSignal::SnapshotChanged);
    }

    // 6. Keep session for INBOX IDLE if supported and not Manual.
    let idle_session = if summary.sync_interval != SyncInterval::Manual && session.supports_idle() {
        if session.select_mailbox("INBOX").await.is_ok() {
            Some((session, permit))
        } else {
            let _ = session.logout().await;
            drop(permit);
            None
        }
    } else {
        let _ = session.logout().await;
        drop(permit);
        None
    };

    Ok(SyncCycleResult {
        initial_sync_completed,
        idle_session,
        rebound_pending_ops,
    })
}

/// Persists inline `cid:` blobs via Copy-Commit-Sweep BEFORE the SQLite `BEGIN IMMEDIATE` commit,
/// skipping already-`Cached` UIDs and using `existing_msg_id` for `HeadersOnly -> Cached` upgrades
/// (including detached-row rebinds), cleans up newly written blobs on DB rollback, and emits
/// lossless `CoreEvent::ThreadMerged`. Returns `true` if any queued `pending_ops` were rebound.
async fn ingest_batch_with_blobs(
    ctx: &WorkerContext,
    batch: Vec<ParsedMessage>,
    notify: Option<NotificationGate>,
) -> Result<bool, CoreError> {
    if batch.is_empty() {
        return Ok(false);
    }

    // Resolve existing `(message_id, body_state)` by UID and detached rows by `rfc_message_id`
    // before writing inline blobs so:
    // - already-Cached UIDs / detached rows skip duplicate blob writes, and
    // - HeadersOnly -> Cached upgrades write inline blobs under `existing_msg_id`.
    let (existing_by_uid, detached_by_rfc_id, notify_candidates) = {
        let first = &batch[0];
        let uids: Vec<u32> = batch.iter().map(|m| m.uid).collect();
        let rfc_ids: Vec<String> = batch
            .iter()
            .filter_map(|m| m.rfc_message_id.clone())
            .collect();
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => {
                let by_uid = store
                    .lookup_existing_messages_by_uid(
                        &ctx.account_id,
                        &first.remote_folder_name,
                        first.uidvalidity,
                        &uids,
                    )
                    .await?;
                let by_rfc = store
                    .lookup_detached_messages_by_rfc_id(
                        &ctx.account_id,
                        &first.remote_folder_name,
                        &rfc_ids,
                    )
                    .await?;
                let candidates = match notify {
                    Some(gate) => match store.seen_rfc_message_ids(&ctx.account_id, &rfc_ids).await
                    {
                        Ok(seen) => {
                            let mut batch_seen = HashSet::new();
                            batch
                                .iter()
                                .filter_map(|msg| {
                                    let rfc_id = msg.rfc_message_id.as_deref()?;
                                    let norm_key = rfc_id.trim().to_ascii_lowercase();
                                    if !gate.eligible(Some(rfc_id), seen.contains(rfc_id))
                                        || !batch_seen.insert(norm_key)
                                    {
                                        return None;
                                    }
                                    Some((
                                        msg.message_id.clone(),
                                        if msg.from_name.trim().is_empty() {
                                            msg.from_address.clone()
                                        } else {
                                            msg.from_name.clone()
                                        },
                                        msg.subject.clone(),
                                    ))
                                })
                                .collect::<Vec<_>>()
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: "mail_core::sync",
                                account_id = %ctx.account_id,
                                error = %err,
                                "seen_rfc_message_ids_read_failed"
                            );
                            Vec::new()
                        }
                    },
                    None => Vec::new(),
                };
                (by_uid, by_rfc, candidates)
            }
            None => {
                return Err(CoreError::Runtime {
                    op: "ingest_lookup_existing",
                    reason: "core_shut_down",
                });
            }
        }
    };

    let mut written_paths = Vec::new();
    let blobs_to_write: Vec<(crate::domain::MessageId, String, Vec<u8>)> = batch
        .iter()
        .flat_map(|msg| {
            let target_msg_id = match existing_by_uid.get(&msg.uid) {
                Some((_, BodyState::Cached, _)) => return Vec::new(),
                Some((existing_id, BodyState::HeadersOnly, _)) => existing_id.clone(),
                None => match msg
                    .rfc_message_id
                    .as_deref()
                    .and_then(|id| detached_by_rfc_id.get(id))
                {
                    Some((_, BodyState::Cached)) => return Vec::new(),
                    Some((detached_id, BodyState::HeadersOnly)) => detached_id.clone(),
                    None => msg.message_id.clone(),
                },
            };
            msg.attachments
                .iter()
                .filter_map(|att| {
                    let uuid = att.blob_uuid.as_ref()?;
                    let bytes = att.inline_bytes.as_ref()?;
                    Some((target_msg_id.clone(), uuid.clone(), bytes.clone()))
                })
                .collect::<Vec<_>>()
        })
        .collect();

    if !blobs_to_write.is_empty() {
        let paths = ctx.paths.clone();
        let acct = ctx.account_id.clone();
        written_paths = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(blobs_to_write.len());
            for (msg_id, blob_uuid, bytes) in blobs_to_write {
                let path = paths.write_blob_atomic(&acct, &msg_id, &blob_uuid, &bytes)?;
                out.push(path);
            }
            Ok::<_, CoreError>(out)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "write_inline_blobs",
            reason: "blob_task_panicked",
        })??;
    }

    let ingest_res = {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => store.ingest_parsed_messages(&ctx.account_id, batch).await,
            None => Err(CoreError::Runtime {
                op: "ingest_parsed_messages",
                reason: "core_shut_down",
            }),
        }
    };

    match ingest_res {
        Ok(outcome) => {
            for merge in outcome.merges {
                let _ = ctx.control_tx.send(CoreEvent::ThreadMerged {
                    account_id: merge.account_id,
                    surviving_thread_id: merge.surviving_thread_id,
                    merged_thread_ids: merge.merged_thread_ids,
                });
            }
            purge_blob_dirs(ctx, outcome.orphaned_parsed_ids).await;
            if !outcome.reconciled_outbox_ids.is_empty() {
                purge_outbox_dirs(ctx, outcome.reconciled_outbox_ids).await;
                let _ = ctx.refresh_tx.send(RefreshSignal::SnapshotChanged);
            }
            emit_new_mail_toasts(ctx, notify_candidates).await;
            Ok(outcome.rebound_pending_ops)
        }
        Err(err) => {
            if !written_paths.is_empty() {
                let _ = tokio::task::spawn_blocking(move || {
                    for p in written_paths {
                        let _ = std::fs::remove_file(p);
                    }
                })
                .await;
            }
            Err(err)
        }
    }
}

/// Resolves committed thread ids and emits exactly one toast per eligible inserted Inbox message.
async fn emit_new_mail_toasts(ctx: &WorkerContext, candidates: Vec<(MessageId, String, String)>) {
    if candidates.is_empty() {
        return;
    }
    let message_ids: Vec<MessageId> = candidates
        .iter()
        .map(|(message_id, _, _)| message_id.clone())
        .collect();
    let threads = {
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => {
                store
                    .thread_ids_for_messages(&ctx.account_id, &message_ids)
                    .await
            }
            None => return,
        }
    };
    let threads = match threads {
        Ok(threads) => threads,
        Err(err) => {
            tracing::warn!(
                target: "mail_core::sync",
                account_id = %ctx.account_id,
                error = %err,
                "notification_thread_lookup_failed"
            );
            return;
        }
    };
    for (message_id, sender_display_name, subject) in candidates {
        let Some(thread_id) = threads.get(&message_id) else {
            continue;
        };
        ctx.notifier.notify(&NewMailToast {
            thread_id: thread_id.clone(),
            sender_display_name,
            subject,
        });
    }
}

/// Best-effort post-commit removal of outbox blob directories for reconciled `Uncertain` rows.
async fn purge_outbox_dirs(ctx: &WorkerContext, outbox_ids: Vec<OutboxId>) {
    if outbox_ids.is_empty() {
        return;
    }
    let paths = ctx.paths.clone();
    let acct = ctx.account_id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for outbox_id in outbox_ids {
            if let Err(err) = paths.purge_outbox_blobs(&acct, &outbox_id) {
                tracing::warn!(
                    target: "mail_core::sync",
                    account_id = %acct,
                    outbox_id = %outbox_id,
                    error = %err,
                    "outbox_blob_cleanup_failed"
                );
            }
        }
    })
    .await;
}

/// Best-effort post-commit removal of blob directories for deleted (or orphaned) message ids.
pub(super) async fn purge_blob_dirs(ctx: &WorkerContext, message_ids: Vec<MessageId>) {
    if message_ids.is_empty() {
        return;
    }
    let paths = ctx.paths.clone();
    let acct = ctx.account_id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for message_id in message_ids {
            if let Err(err) = paths.purge_message_blobs(&acct, &message_id) {
                tracing::warn!(
                    target: "mail_core::sync",
                    account_id = %acct,
                    message_id = %message_id,
                    error = %err,
                    "blob_cleanup_failed"
                );
            }
        }
    })
    .await;
}
