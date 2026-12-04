//! Per-account worker event loop: IDLE cycling, polling, manual pause, and backoff.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, mpsc};

use super::cycle::execute_sync_cycle;
use super::{WorkerCommand, WorkerContext};
use crate::domain::{SyncConnectivity, SyncInterval};
use crate::error::CoreError;
use crate::net::{IdleOutcome, ImapSyncSession};

pub(super) async fn run_account_worker(ctx: WorkerContext, mut cmd_rx: mpsc::UnboundedReceiver<WorkerCommand>) {
    let mut backoff = ctx.timing.initial_backoff;
    let mut idle_session: Option<(Box<dyn ImapSyncSession>, OwnedSemaphorePermit)> = None;
    let mut initial_boot = true;
    let mut run_sync_immediately = false;
    let mut wake_pending = false;
    let mut rebound_followup_done = false;
    let mut missing_credentials_paused = false;

    'worker: loop {
        if ctx.cancelled.load(Ordering::SeqCst) {
            break;
        }
        // Drain queued commands and coalesce multiple ManualSyncs into one immediate sync.
        let mut should_shutdown = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WorkerCommand::Shutdown => {
                    should_shutdown = true;
                    break;
                }
                WorkerCommand::ManualSync => {
                    backoff = ctx.timing.initial_backoff;
                    missing_credentials_paused = false;
                    initial_boot = false;
                    run_sync_immediately = true;
                }
                WorkerCommand::WakePendingOps => {
                    wake_pending = true;
                }
                WorkerCommand::ReloadConfig { sync_now } => {
                    backoff = ctx.timing.initial_backoff;
                    missing_credentials_paused = false;
                    initial_boot = false;
                    if let Some((sess, permit)) = idle_session.take() {
                        let _ = sess.logout().await;
                        drop(permit);
                    }
                    if sync_now {
                        run_sync_immediately = true;
                    }
                }
            }
        }
        if should_shutdown {
            break;
        }

        let (summary, initial_done) = match ctx.load_account_and_init_flag().await {
            Ok(Some(pair)) => pair,
            Ok(None) => break,
            Err(_) => {
                match wait_for_backoff_or_command(&ctx, &mut cmd_rx, backoff, None).await {
                    BackoffWake::Shutdown => break,
                    BackoffWake::Elapsed => {
                        backoff = (backoff * 2).min(ctx.timing.max_backoff);
                    }
                    BackoffWake::SyncNow => {
                        backoff = ctx.timing.initial_backoff;
                        run_sync_immediately = true;
                    }
                    BackoffWake::ReloadOnly => {
                        backoff = ctx.timing.initial_backoff;
                    }
                }
                continue;
            }
        };

        let should_wake = std::mem::take(&mut wake_pending);
        if initial_boot {
            initial_boot = false;
            if summary.sync_interval != SyncInterval::Manual {
                run_sync_immediately = true;
            }
        } else if should_wake
            && !missing_credentials_paused
            && summary.sync_interval != SyncInterval::Manual
        {
            run_sync_immediately = true;
        }

        // If paused on missing credentials, wait indefinitely for ReloadConfig / ManualSync / Shutdown.
        // Triage wakes only re-emit the current status with a fresh pending count.
        if missing_credentials_paused {
            loop {
                match cmd_rx.recv().await {
                    Some(WorkerCommand::Shutdown) | None => break 'worker,
                    Some(WorkerCommand::ManualSync) => {
                        backoff = ctx.timing.initial_backoff;
                        missing_credentials_paused = false;
                        run_sync_immediately = true;
                    }
                    Some(WorkerCommand::WakePendingOps) => {
                        ctx.emit_status(SyncConnectivity::Offline, initial_done, true)
                            .await;
                        continue;
                    }
                    Some(WorkerCommand::ReloadConfig { sync_now }) => {
                        backoff = ctx.timing.initial_backoff;
                        missing_credentials_paused = false;
                        if sync_now {
                            run_sync_immediately = true;
                        }
                    }
                }
                break;
            }
            continue;
        }

        // If configured as Manual and no explicit ManualSync / remap sync is requested, pause cleanly.
        if summary.sync_interval == SyncInterval::Manual && !run_sync_immediately {
            if let Some((sess, permit)) = idle_session.take() {
                let _ = sess.logout().await;
                drop(permit);
            }
            ctx.emit_status(SyncConnectivity::ManualPaused, initial_done, false)
                .await;
            loop {
                match cmd_rx.recv().await {
                    Some(WorkerCommand::Shutdown) | None => break 'worker,
                    Some(WorkerCommand::ManualSync) => {
                        backoff = ctx.timing.initial_backoff;
                        run_sync_immediately = true;
                    }
                    Some(WorkerCommand::WakePendingOps) => {
                        ctx.emit_status(SyncConnectivity::ManualPaused, initial_done, false)
                            .await;
                        continue;
                    }
                    Some(WorkerCommand::ReloadConfig { sync_now }) => {
                        backoff = ctx.timing.initial_backoff;
                        run_sync_immediately = sync_now;
                    }
                }
                break;
            }
            continue;
        }

        if run_sync_immediately {
            run_sync_immediately = false;
            ctx.emit_status(SyncConnectivity::Syncing, initial_done, false)
                .await;

            match execute_sync_cycle(&ctx, &summary).await {
                Ok(cycle) => {
                    backoff = ctx.timing.initial_backoff;
                    let final_conn = if summary.sync_interval == SyncInterval::Manual {
                        SyncConnectivity::ManualPaused
                    } else {
                        SyncConnectivity::Online
                    };
                    ctx.emit_status(final_conn, cycle.initial_sync_completed, false)
                        .await;

                    // Coalesce any commands that arrived while this sync was in-flight.
                    let mut coalesced_resync = false;
                    let mut reloaded = false;
                    let mut wake_during_sync = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            WorkerCommand::Shutdown => {
                                should_shutdown = true;
                                break;
                            }
                            WorkerCommand::ManualSync => {
                                backoff = ctx.timing.initial_backoff;
                                // Fresh sync just finished; preserve any pending `coalesced_resync` from ReloadConfig.
                            }
                            WorkerCommand::WakePendingOps => {
                                wake_during_sync = true;
                            }
                            WorkerCommand::ReloadConfig { sync_now } => {
                                backoff = ctx.timing.initial_backoff;
                                reloaded = true;
                                if let Some((sess, permit)) = idle_session.take() {
                                    let _ = sess.logout().await;
                                    drop(permit);
                                }
                                coalesced_resync |= sync_now;
                            }
                        }
                    }
                    if wake_during_sync {
                        if reloaded {
                            // Re-evaluate against the freshly reloaded sync_interval on the next iteration.
                            wake_pending = true;
                        } else if summary.sync_interval != SyncInterval::Manual {
                            coalesced_resync = true;
                        }
                    }
                    if cycle.rebound_pending_ops
                        && !rebound_followup_done
                        && !reloaded
                        && summary.sync_interval != SyncInterval::Manual
                    {
                        // Deferred chained ops were rebound to concrete UIDs during fetch; run one
                        // bounded immediate replay cycle instead of waiting for IDLE/poll timeout.
                        coalesced_resync = true;
                        rebound_followup_done = true;
                    } else if !cycle.rebound_pending_ops {
                        rebound_followup_done = false;
                    }
                    if should_shutdown {
                        if let Some((sess, permit)) = cycle.idle_session {
                            let _ = sess.logout().await;
                            drop(permit);
                        }
                        break;
                    }
                    if coalesced_resync || reloaded {
                        if let Some((sess, permit)) = cycle.idle_session {
                            let _ = sess.logout().await;
                            drop(permit);
                        }
                        run_sync_immediately = coalesced_resync;
                        continue;
                    }

                    // Hand off idle-capable session if not in Manual mode and IDLE is supported.
                    if summary.sync_interval != SyncInterval::Manual
                        && cycle.idle_session.is_some()
                    {
                        if let Some((old_sess, old_permit)) = idle_session.take() {
                            let _ = old_sess.logout().await;
                            drop(old_permit);
                        }
                        idle_session = cycle.idle_session;
                    } else if let Some((sess, permit)) = cycle.idle_session {
                        let _ = sess.logout().await;
                        drop(permit);
                    }
                }
                Err(CoreError::MissingCredentials { .. }) => {
                    tracing::warn!(
                        target: "mail_core::sync",
                        account_id = %ctx.account_id,
                        "sync_paused_missing_credentials"
                    );
                    if let Some((sess, permit)) = idle_session.take() {
                        let _ = sess.logout().await;
                        drop(permit);
                    }
                    missing_credentials_paused = true;
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, true)
                        .await;
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        target: "mail_core::sync",
                        account_id = %ctx.account_id,
                        error = %err,
                        backoff_secs = backoff.as_secs(),
                        "sync_cycle_failed"
                    );
                    if let Some((sess, permit)) = idle_session.take() {
                        let _ = sess.logout().await;
                        drop(permit);
                    }
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, false)
                        .await;

                    if summary.sync_interval == SyncInterval::Manual {
                        backoff = ctx.timing.initial_backoff;
                        loop {
                            match cmd_rx.recv().await {
                                Some(WorkerCommand::Shutdown) | None => break 'worker,
                                Some(WorkerCommand::ManualSync) => {
                                    run_sync_immediately = true;
                                }
                                Some(WorkerCommand::WakePendingOps) => {
                                    ctx.emit_status(SyncConnectivity::Offline, initial_done, false)
                                        .await;
                                    continue;
                                }
                                Some(WorkerCommand::ReloadConfig { sync_now }) => {
                                    run_sync_immediately = sync_now;
                                }
                            }
                            break;
                        }
                        continue;
                    }

                    let offline = Some((SyncConnectivity::Offline, initial_done));
                    match wait_for_backoff_or_command(&ctx, &mut cmd_rx, backoff, offline).await {
                        BackoffWake::Shutdown => break,
                        BackoffWake::Elapsed => {
                            backoff = (backoff * 2).min(ctx.timing.max_backoff);
                            run_sync_immediately = true;
                        }
                        BackoffWake::SyncNow => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = true;
                        }
                        BackoffWake::ReloadOnly => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = false;
                        }
                    }
                    continue;
                }
            }
        }

        // Background wait phase: IDLE (<= 25m cycle) or polling interval.
        if summary.sync_interval == SyncInterval::Manual {
            continue;
        }

        if let Some((mut sess, permit)) = idle_session.take() {
            match sess
                .idle_until(ctx.timing.max_idle_cycle, Arc::clone(&ctx.interrupt))
                .await
            {
                Ok(IdleOutcome::MailboxChanged) => {
                    idle_session = Some((sess, permit));
                    run_sync_immediately = true;
                }
                Ok(IdleOutcome::CycleElapsed) => {
                    idle_session = Some((sess, permit));
                    run_sync_immediately = true;
                }
                Ok(IdleOutcome::Interrupted) => {
                    idle_session = Some((sess, permit));
                    // Loop top drains commands (ManualSync / ReloadConfig / Shutdown).
                }
                Err(err) => {
                    tracing::warn!(
                        target: "mail_core::sync",
                        account_id = %ctx.account_id,
                        error = %err,
                        "imap_idle_failed"
                    );
                    let _ = sess.logout().await;
                    drop(permit);
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, false)
                        .await;
                    let offline = Some((SyncConnectivity::Offline, initial_done));
                    match wait_for_backoff_or_command(&ctx, &mut cmd_rx, backoff, offline).await {
                        BackoffWake::Shutdown => break,
                        BackoffWake::Elapsed => {
                            backoff = (backoff * 2).min(ctx.timing.max_backoff);
                            run_sync_immediately = true;
                        }
                        BackoffWake::SyncNow => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = true;
                        }
                        BackoffWake::ReloadOnly => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = false;
                        }
                    }
                }
            }
        } else {
            let poll_dur = ctx
                .timing
                .poll_override
                .or_else(|| summary.sync_interval.poll_duration())
                .unwrap_or(Duration::from_secs(300));

            let mut wake_reason_shutdown = false;
            tokio::select! {
                _ = tokio::time::sleep(poll_dur) => {
                    run_sync_immediately = true;
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(WorkerCommand::Shutdown) | None => wake_reason_shutdown = true,
                        Some(WorkerCommand::ManualSync) => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = true;
                        }
                        Some(WorkerCommand::WakePendingOps) => {
                            run_sync_immediately = true;
                        }
                        Some(WorkerCommand::ReloadConfig { sync_now }) => {
                            backoff = ctx.timing.initial_backoff;
                            run_sync_immediately = sync_now;
                        }
                    }
                }
            }
            if wake_reason_shutdown {
                break;
            }
        }
    }

    if let Some((sess, permit)) = idle_session.take() {
        let _ = sess.logout().await;
        drop(permit);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackoffWake {
    Elapsed,
    Shutdown,
    SyncNow,
    ReloadOnly,
}

/// Waits out `backoff` without resetting it. A `WakePendingOps` re-emits `status` (the current
/// connectivity) with a fresh `pending_ops_count` and keeps waiting on the same deadline.
async fn wait_for_backoff_or_command(
    ctx: &WorkerContext,
    cmd_rx: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    backoff: Duration,
    status: Option<(SyncConnectivity, bool)>,
) -> BackoffWake {
    let sleep = tokio::time::sleep(backoff);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return BackoffWake::Elapsed,
            cmd = cmd_rx.recv() => match cmd {
                Some(WorkerCommand::Shutdown) | None => return BackoffWake::Shutdown,
                Some(WorkerCommand::ManualSync) => return BackoffWake::SyncNow,
                Some(WorkerCommand::WakePendingOps) => {
                    if let Some((connectivity, initial_done)) = status {
                        ctx.emit_status(connectivity, initial_done, false).await;
                    }
                }
                Some(WorkerCommand::ReloadConfig { sync_now: true }) => return BackoffWake::SyncNow,
                Some(WorkerCommand::ReloadConfig { sync_now: false }) => return BackoffWake::ReloadOnly,
            }
        }
    }
}
