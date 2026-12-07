//! Offline triage replay: drains `pending_ops` in strict `op_seq` order over a read-write
//! `SELECT` before each sync cycle's fetch, with per-op `UIDVALIDITY` and UID-existence checks.

use std::sync::atomic::Ordering;

use super::WorkerContext;
use crate::domain::{MessageId, OutboxId, PendingOpType, StandardFolder};
use crate::error::CoreError;
use crate::net::{ImapSyncSession, RemoteFlag};
use crate::service::RefreshSignal;
use crate::store::sync::FolderSyncCursor;
use crate::store::{ConfirmedMove, PendingOpRecord};

/// Summary of one replay drain.
#[derive(Debug, Default)]
pub(super) struct ReplayOutcome {
    pub(super) local_changed: bool,
}

/// Runs `$body` (an async store call bound to `$store`) under the shared store lock.
macro_rules! with_store {
    ($ctx:expr, $op:literal, |$store:ident| $body:expr) => {{
        let guard = $ctx.store.lock().await;
        match guard.as_ref() {
            Some($store) => $body.await,
            None => Err(CoreError::Runtime {
                op: $op,
                reason: "core_shut_down",
            }),
        }
    }};
}

struct Drain {
    outcome: ReplayOutcome,
    pruned: Vec<MessageId>,
    /// Remote folder currently `SELECT`ed read-write and its server `UIDVALIDITY`.
    selected: Option<(String, u32)>,
}

/// Drains `ctx.account_id`'s queue. Transport/timeout errors abort with `Err` and leave the
/// failing op (and every later op) queued. Local changes always emit `MailboxUpdated` and clean
/// pruned blob directories post-commit, even when the drain aborts.
pub(super) async fn replay_pending_ops(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    cursors: &[FolderSyncCursor],
) -> Result<ReplayOutcome, CoreError> {
    let mut drain = Drain {
        outcome: ReplayOutcome::default(),
        pruned: Vec::new(),
        selected: None,
    };
    let res = drain_queue(ctx, session, cursors, &mut drain).await;

    super::cycle::purge_blob_dirs(ctx, std::mem::take(&mut drain.pruned)).await;
    if drain.outcome.local_changed {
        let _ = ctx
            .refresh_tx
            .send(RefreshSignal::MailboxUpdated(ctx.account_id.clone()));
    }
    res.map(|()| drain.outcome)
}

async fn drain_queue(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    cursors: &[FolderSyncCursor],
    drain: &mut Drain,
) -> Result<(), CoreError> {
    let mut after_op_seq = 0_i64;
    loop {
        if ctx.cancelled.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "replay_pending_ops",
                reason: "cancelled",
            });
        }
        let next = with_store!(ctx, "replay_load_ops", |store| store.load_pending_ops(
            &ctx.account_id,
            after_op_seq,
            1
        ))?;
        let Some(op) = next.into_iter().next() else {
            return Ok(());
        };
        after_op_seq = op.op_seq;
        if let Err(err) = replay_one(ctx, session, cursors, &op, drain).await {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                op_type = op.op_type.as_db_str(),
                error = %err,
                "replay_aborted"
            );
            return Err(err);
        }
    }
}

fn is_unselectable(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::ConnectionFailed {
            reason: "folder_not_found" | "imap_select_failed",
            ..
        }
    )
}

fn is_rejected(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::ConnectionFailed {
            reason: "imap_command_rejected",
            ..
        }
    )
}

fn log_op(ctx: &WorkerContext, op: &PendingOpRecord, outcome: &'static str) {
    tracing::info!(
        target: "mail_core::replay",
        account_id = %ctx.account_id,
        op_seq = op.op_seq,
        op_type = op.op_type.as_db_str(),
        outcome,
        "replay_op"
    );
}

async fn cancel(
    ctx: &WorkerContext,
    op: &PendingOpRecord,
    drain: &mut Drain,
    why: &'static str,
) -> Result<(), CoreError> {
    let changed = with_store!(ctx, "replay_cancel_op", |store| store
        .cancel_pending_op_reverting_folder(&ctx.account_id, op.op_seq))?;
    drain.outcome.local_changed |= changed;
    log_op(ctx, op, why);
    Ok(())
}

async fn complete(ctx: &WorkerContext, op: &PendingOpRecord) -> Result<(), CoreError> {
    with_store!(ctx, "replay_complete_op", |store| store
        .complete_pending_op(&ctx.account_id, op.op_seq))?;
    log_op(ctx, op, "completed");
    Ok(())
}

async fn prune(
    ctx: &WorkerContext,
    op: &PendingOpRecord,
    drain: &mut Drain,
) -> Result<(), CoreError> {
    let pruned = with_store!(ctx, "replay_prune_op", |store| store
        .prune_message_for_op(&ctx.account_id, op.op_seq))?;
    if let Some(id) = pruned {
        drain.pruned.push(id);
    }
    drain.outcome.local_changed = true;
    log_op(ctx, op, "pruned_missing_uid");
    Ok(())
}

async fn confirm(
    ctx: &WorkerContext,
    op: &PendingOpRecord,
    dest: ConfirmedMove,
    drain: &mut Drain,
) -> Result<(), CoreError> {
    let resolved = dest.dest_uid.is_some();
    let pruned = with_store!(ctx, "replay_confirm_move", |store| store.confirm_move(
        &ctx.account_id,
        op.op_seq,
        dest
    ))?;
    if let Some(id) = pruned {
        drain.pruned.push(id);
    }
    drain.outcome.local_changed = true;
    log_op(
        ctx,
        op,
        if resolved {
            "move_confirmed"
        } else {
            "move_dest_unresolved"
        },
    );
    Ok(())
}

async fn replay_one(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    cursors: &[FolderSyncCursor],
    op: &PendingOpRecord,
    drain: &mut Drain,
) -> Result<(), CoreError> {
    if op.op_type == PendingOpType::AppendToSent {
        return replay_append_to_sent(ctx, session, cursors, op, drain).await;
    }

    let (Some(source), Some(expected_uidvalidity), Some(uid)) = (
        op.source_remote_folder.as_deref(),
        op.expected_uidvalidity,
        op.source_uid,
    ) else {
        if op.source_remote_folder.is_some()
            && op.source_uid.is_none()
            && op.rfc_message_id.is_some()
            && op.message_id.is_some()
        {
            log_op(ctx, op, "deferred_awaiting_rebind");
            return Ok(());
        }
        return cancel(ctx, op, drain, "cancelled_missing_coordinates").await;
    };

    let server_uidvalidity = match &drain.selected {
        Some((name, uv)) if name == source => *uv,
        _ => {
            drain.selected = None;
            match session.select_mailbox_rw(source).await {
                Ok(sel) => {
                    drain.selected = Some((source.to_owned(), sel.uidvalidity));
                    sel.uidvalidity
                }
                Err(err) if is_unselectable(&err) => {
                    return cancel(ctx, op, drain, "cancelled_source_unselectable").await;
                }
                Err(err) => return Err(err),
            }
        }
    };

    if server_uidvalidity != expected_uidvalidity {
        // Never STORE/MOVE/EXPUNGE against a stale epoch: cancel every stale op of this folder.
        let cancelled = with_store!(ctx, "replay_cancel_stale_epoch", |store| store
            .cancel_stale_epoch_ops(&ctx.account_id, source, server_uidvalidity))?;
        drain.outcome.local_changed |= cancelled > 0;
        tracing::info!(
            target: "mail_core::replay",
            account_id = %ctx.account_id,
            op_seq = op.op_seq,
            cancelled,
            "replay_stale_epoch_cancelled"
        );
        return Ok(());
    }

    let exists = session.uid_exists(uid).await?;

    match op.op_type {
        PendingOpType::Expunge => {
            if exists {
                match session.uid_store_flag(uid, RemoteFlag::Deleted, true).await {
                    Ok(()) if session.supports_uidplus() => match session.uid_expunge(uid).await {
                        Ok(()) => {}
                        Err(err) if is_rejected(&err) => {}
                        Err(err) => return Err(err),
                    },
                    Ok(()) => {}
                    Err(err) if is_rejected(&err) => {
                        return cancel(ctx, op, drain, "cancelled_rejected").await;
                    }
                    Err(err) => return Err(err),
                }
            }
            complete(ctx, op).await
        }
        PendingOpType::SetRead | PendingOpType::SetStarred => {
            if !exists {
                return prune(ctx, op, drain).await;
            }
            let flag = if op.op_type == PendingOpType::SetRead {
                RemoteFlag::Seen
            } else {
                RemoteFlag::Flagged
            };
            match session
                .uid_store_flag(uid, flag, op.payload == "true")
                .await
            {
                Ok(()) => complete(ctx, op).await,
                Err(err) if is_rejected(&err) => cancel(ctx, op, drain, "cancelled_rejected").await,
                Err(err) => Err(err),
            }
        }
        PendingOpType::Archive | PendingOpType::MoveToTrash | PendingOpType::MarkNotJunk => {
            let dest_folder = match op.op_type {
                PendingOpType::Archive => StandardFolder::Archive,
                PendingOpType::MoveToTrash => StandardFolder::Trash,
                _ => StandardFolder::Inbox,
            };
            let Some(dest) = cursors
                .iter()
                .find(|c| c.standard_folder == dest_folder)
                .map(|c| c.remote_folder_name.as_str())
            else {
                return cancel(ctx, op, drain, "cancelled_missing_destination").await;
            };

            if !exists {
                // Crash-safe idempotency: a previous run may have moved it before closing the op.
                return match resolve_dest_uid(ctx, session, dest, op, drain).await? {
                    Some((dest_uidvalidity, Some(dest_uid))) => {
                        let confirmed = ConfirmedMove {
                            dest_remote_folder: dest.to_owned(),
                            dest_uidvalidity,
                            dest_uid: Some(dest_uid),
                        };
                        confirm(ctx, op, confirmed, drain).await
                    }
                    _ => prune(ctx, op, drain).await,
                };
            }

            let moved = if session.supports_move() {
                session.uid_move(uid, dest).await
            } else {
                session.uid_copy(uid, dest).await
            };
            match moved {
                Ok(()) => {}
                Err(err) if is_rejected(&err) => {
                    return cancel(ctx, op, drain, "cancelled_rejected").await;
                }
                Err(err) => return Err(err),
            }
            if !session.supports_move() {
                // COPY landed; a rejected \Deleted/EXPUNGE leaves a source copy but the move stands.
                match session.uid_store_flag(uid, RemoteFlag::Deleted, true).await {
                    Ok(()) if session.supports_uidplus() => match session.uid_expunge(uid).await {
                        Ok(()) => {}
                        Err(err) if is_rejected(&err) => {}
                        Err(err) => return Err(err),
                    },
                    Ok(()) => {}
                    Err(err) if is_rejected(&err) => {}
                    Err(err) => return Err(err),
                }
            }

            let fallback_uidvalidity = cursors
                .iter()
                .find(|c| c.standard_folder == dest_folder)
                .and_then(|c| c.uidvalidity)
                .unwrap_or(0);
            let (dest_uidvalidity, dest_uid) = resolve_dest_uid(ctx, session, dest, op, drain)
                .await?
                .unwrap_or((fallback_uidvalidity, None));
            let confirmed = ConfirmedMove {
                dest_remote_folder: dest.to_owned(),
                dest_uidvalidity,
                dest_uid,
            };
            confirm(ctx, op, confirmed, drain).await
        }
        PendingOpType::AppendToSent => {
            // Handled before the coordinate guard; unreachable for this match.
            Ok(())
        }
    }
}

/// Appends the stored `sent.eml` to the mapped Sent folder, resolves coordinates when available,
/// deletes the op, and prunes the outbox snapshot directory after commit. Any failure leaves the
/// op queued for the next sync.
async fn replay_append_to_sent(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    cursors: &[FolderSyncCursor],
    op: &PendingOpRecord,
    drain: &mut Drain,
) -> Result<(), CoreError> {
    let Some(sent_folder) = cursors
        .iter()
        .find(|cursor| cursor.standard_folder == StandardFolder::Sent)
        .map(|cursor| cursor.remote_folder_name.clone())
    else {
        log_op(ctx, op, "append_deferred_missing_sent_folder");
        return Ok(());
    };
    let Some(outbox_id) = op.outbox_id.clone() else {
        log_op(ctx, op, "append_deferred_missing_outbox_id");
        return Ok(());
    };

    // A previous APPEND may have landed before its completion transaction failed.
    if op.rfc_message_id.is_some() {
        match lookup_sent_coordinates(ctx, session, op, &sent_folder, drain).await {
            SentCoordinates::Found { uidvalidity, uid } => {
                return finish_append(
                    ctx,
                    op,
                    &sent_folder,
                    &outbox_id,
                    (uidvalidity, uid),
                    drain,
                    "append_completed_existing",
                )
                .await;
            }
            SentCoordinates::Missing { .. } => {}
            SentCoordinates::Unavailable => {
                log_op(ctx, op, "append_lookup_failed");
                return Ok(());
            }
        }
    }

    let eml = {
        let paths = ctx.paths.clone();
        let acct = ctx.account_id.clone();
        let oid = outbox_id.clone();
        tokio::task::spawn_blocking(move || paths.read_outbox_eml_verified(&acct, &oid)).await
    };
    let eml = match eml {
        Ok(Ok(Some(eml))) => eml,
        Ok(Ok(None)) => {
            log_op(ctx, op, "append_deferred_missing_eml");
            return Ok(());
        }
        Ok(Err(err)) => {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                error = %err,
                "append_read_error"
            );
            log_op(ctx, op, "append_read_error");
            return Ok(());
        }
        Err(_) => {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                "append_read_task_panicked"
            );
            log_op(ctx, op, "append_read_error");
            return Ok(());
        }
    };

    match session.append_message(&sent_folder, &eml).await {
        Ok(()) => {}
        Err(err) if is_rejected(&err) => {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                "append_rejected"
            );
            log_op(ctx, op, "append_rejected");
            return Ok(());
        }
        Err(err) => return Err(err),
    }

    // The APPEND was confirmed; coordinate lookup is best-effort so a transient failure here
    // never leaves the op queued for a duplicate second append.
    let dest = match lookup_sent_coordinates(ctx, session, op, &sent_folder, drain).await {
        SentCoordinates::Found { uidvalidity, uid }
        | SentCoordinates::Missing {
            uidvalidity, uid, ..
        } => (uidvalidity, uid),
        SentCoordinates::Unavailable => (None, None),
    };
    finish_append(
        ctx,
        op,
        &sent_folder,
        &outbox_id,
        dest,
        drain,
        "append_completed",
    )
    .await
}

enum SentCoordinates {
    Found {
        uidvalidity: Option<u32>,
        uid: Option<u32>,
    },
    Missing {
        uidvalidity: Option<u32>,
        uid: Option<u32>,
    },
    Unavailable,
}

async fn lookup_sent_coordinates(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    op: &PendingOpRecord,
    sent_folder: &str,
    drain: &mut Drain,
) -> SentCoordinates {
    drain.selected = None;
    let selected = match session.select_mailbox(sent_folder).await {
        Ok(selected) => selected,
        Err(err) => {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                error = %err,
                "append_sent_examine_failed"
            );
            return SentCoordinates::Unavailable;
        }
    };
    let Some(rfc_id) = op.rfc_message_id.as_deref() else {
        return SentCoordinates::Missing {
            uidvalidity: Some(selected.uidvalidity),
            uid: None,
        };
    };
    match session.uid_search_message_id(rfc_id).await {
        Ok(candidates) if !candidates.is_empty() => {
            let uid = match with_store!(ctx, "replay_append_bound_uids", |store| store
                .lookup_existing_messages_by_uid(
                    &ctx.account_id,
                    sent_folder,
                    selected.uidvalidity,
                    &candidates,
                )) {
                Ok(bound) => candidates
                    .iter()
                    .rev()
                    .copied()
                    .find(|uid| !bound.contains_key(uid)),
                Err(err) => {
                    tracing::warn!(
                        target: "mail_core::replay",
                        account_id = %ctx.account_id,
                        op_seq = op.op_seq,
                        error = %err,
                        "append_coordinate_lookup_failed"
                    );
                    None
                }
            };
            SentCoordinates::Found {
                uidvalidity: Some(selected.uidvalidity),
                uid,
            }
        }
        Ok(_) => SentCoordinates::Missing {
            uidvalidity: Some(selected.uidvalidity),
            uid: None,
        },
        Err(err) => {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %ctx.account_id,
                op_seq = op.op_seq,
                error = %err,
                "append_uid_search_failed"
            );
            SentCoordinates::Unavailable
        }
    }
}

async fn finish_append(
    ctx: &WorkerContext,
    op: &PendingOpRecord,
    sent_folder: &str,
    outbox_id: &OutboxId,
    dest: (Option<u32>, Option<u32>),
    drain: &mut Drain,
    outcome: &'static str,
) -> Result<(), CoreError> {
    with_store!(ctx, "replay_append_complete", |store| store
        .complete_append_to_sent(
            &ctx.account_id,
            op.op_seq,
            sent_folder.to_owned(),
            dest.0,
            dest.1,
        ))?;
    drain.outcome.local_changed = true;

    let paths = ctx.paths.clone();
    let acct = ctx.account_id.clone();
    let oid = outbox_id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = paths.purge_outbox_blobs(&acct, &oid) {
            tracing::warn!(
                target: "mail_core::replay",
                account_id = %acct,
                outbox_id = %oid,
                error = %err,
                "append_outbox_blob_cleanup_failed"
            );
        }
    })
    .await;
    log_op(ctx, op, outcome);
    Ok(())
}

/// `EXAMINE dest` + `UID SEARCH HEADER Message-ID`, returning `(dest_uidvalidity, highest UID not
/// already bound locally in that folder/epoch)`. `None` when `dest` is not selectable.
async fn resolve_dest_uid(
    ctx: &WorkerContext,
    session: &mut dyn ImapSyncSession,
    dest: &str,
    op: &PendingOpRecord,
    drain: &mut Drain,
) -> Result<Option<(u32, Option<u32>)>, CoreError> {
    // EXAMINE replaces the read-write selection; the next op must re-SELECT.
    drain.selected = None;
    let selected = match session.select_mailbox(dest).await {
        Ok(sel) => sel,
        Err(err) if is_unselectable(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(rfc_message_id) = op.rfc_message_id.as_deref() else {
        return Ok(Some((selected.uidvalidity, None)));
    };
    let candidates = session.uid_search_message_id(rfc_message_id).await?;
    if candidates.is_empty() {
        return Ok(Some((selected.uidvalidity, None)));
    }
    let bound = with_store!(ctx, "replay_lookup_bound_uids", |store| store
        .lookup_existing_messages_by_uid(
            &ctx.account_id,
            dest,
            selected.uidvalidity,
            &candidates
        ))?;
    let pick = candidates
        .iter()
        .rev()
        .copied()
        .find(|uid| !bound.contains_key(uid));
    Ok(Some((selected.uidvalidity, pick)))
}
