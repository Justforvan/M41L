//! Supervised per-account `AccountWorker` with `<= 2` background + `1` priority socket cap,
//! `<= 25m` IDLE cycling, polling fallback, `Manual` pause, `5s -> 60s` backoff, and `NoEntry` pause.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc};
use tokio::task::JoinHandle;

use super::ingest::{
    MAX_CACHED_MESSAGE_BYTES, ParsedMessage, RawImapMessage, SYNC_WINDOW_MS, parse_imap_message,
};
use crate::credentials::{CredentialSlot, CredentialStore};
use crate::domain::{
    AccountId, AccountSummary, SyncConnectivity, SyncInterval, SyncStatus,
};
use crate::error::CoreError;
use crate::net::{ConnectionParams, IdleOutcome, ImapBackend, ImapSyncSession};
use crate::service::{CoreEvent, RefreshSignal};
use crate::storage_paths::AppPaths;
use crate::store::SqliteStore;

/// Maximum background IMAP sockets per account (`Inbox` IDLE + command/sync).
pub const MAX_BACKGROUND_SOCKETS_PER_ACCOUNT: usize = 2;

/// Interactive priority IMAP socket permits per account (`<= 3` total sockets per account).
pub const INTERACTIVE_PRIORITY_SLOTS_PER_ACCOUNT: usize = 1;

/// Maximum IMAP `IDLE` duration before sending `DONE` and re-cycling (`25 minutes`).
pub const MAX_IDLE_CYCLE: Duration = Duration::from_secs(25 * 60);

/// Initial and maximum exponential backoff durations (`5s -> 60s`).
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(5);
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

const HEADER_FETCH_CHUNK: usize = 100;
const FULL_FETCH_CHUNK: usize = 50;

/// Tunable timing configuration for `SyncSupervisor` (production defaults or fast test values).
#[derive(Debug, Clone, Copy)]
pub struct SyncTimingConfig {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub max_idle_cycle: Duration,
    pub poll_override: Option<Duration>,
}

impl Default for SyncTimingConfig {
    fn default() -> Self {
        Self {
            initial_backoff: INITIAL_BACKOFF,
            max_backoff: MAX_BACKOFF,
            max_idle_cycle: MAX_IDLE_CYCLE,
            poll_override: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum WorkerCommand {
    ManualSync,
    ReloadConfig { sync_now: bool },
    Shutdown,
}

struct WorkerEntry {
    cmd_tx: mpsc::UnboundedSender<WorkerCommand>,
    interrupt: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    priority_slot: Arc<Semaphore>,
    #[cfg(test)]
    bg_sockets: Arc<Semaphore>,
    handle: JoinHandle<()>,
}

/// Supervises one `AccountWorker` per active account and manages the per-account socket budgets.
pub struct SyncSupervisor {
    paths: AppPaths,
    store: Arc<Mutex<Option<SqliteStore>>>,
    keyring_edit_lock: Arc<Mutex<()>>,
    credentials: Arc<dyn CredentialStore>,
    imap: Arc<dyn ImapBackend>,
    control_tx: mpsc::UnboundedSender<CoreEvent>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
    timing: SyncTimingConfig,
    workers: Mutex<HashMap<AccountId, WorkerEntry>>,
}

impl SyncSupervisor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: AppPaths,
        store: Arc<Mutex<Option<SqliteStore>>>,
        keyring_edit_lock: Arc<Mutex<()>>,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        control_tx: mpsc::UnboundedSender<CoreEvent>,
        refresh_tx: broadcast::Sender<RefreshSignal>,
        timing: SyncTimingConfig,
    ) -> Self {
        Self {
            paths,
            store,
            keyring_edit_lock,
            credentials,
            imap,
            control_tx,
            refresh_tx,
            timing,
            workers: Mutex::new(HashMap::new()),
        }
    }

    /// Starts an `AccountWorker` for `account_id` if the backend supports sync and one is not already running.
    pub async fn ensure_worker(&self, account_id: AccountId) {
        if !self.imap.supports_sync() {
            return;
        }
        let mut guard = self.workers.lock().await;
        if guard.contains_key(&account_id) {
            return;
        }

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let interrupt = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        let priority_slot = Arc::new(Semaphore::new(INTERACTIVE_PRIORITY_SLOTS_PER_ACCOUNT));
        let bg_sockets = Arc::new(Semaphore::new(MAX_BACKGROUND_SOCKETS_PER_ACCOUNT));

        let ctx = WorkerContext {
            account_id: account_id.clone(),
            paths: self.paths.clone(),
            store: Arc::clone(&self.store),
            keyring_edit_lock: Arc::clone(&self.keyring_edit_lock),
            credentials: Arc::clone(&self.credentials),
            imap: Arc::clone(&self.imap),
            control_tx: self.control_tx.clone(),
            refresh_tx: self.refresh_tx.clone(),
            timing: self.timing,
            interrupt: Arc::clone(&interrupt),
            cancelled: Arc::clone(&cancelled),
            bg_sockets: Arc::clone(&bg_sockets),
        };

        let handle = tokio::spawn(run_account_worker(ctx, cmd_rx));
        guard.insert(
            account_id,
            WorkerEntry {
                cmd_tx,
                interrupt,
                cancelled,
                priority_slot,
                #[cfg(test)]
                bg_sockets,
                handle,
            },
        );
    }

    /// Triggers an immediate manual sync for one account (or all active accounts when `None`),
    /// resetting backoff and coalescing cleanly with any in-flight sync.
    pub async fn trigger_manual_sync(&self, account_id: Option<&AccountId>) {
        let guard = self.workers.lock().await;
        match account_id {
            Some(id) => {
                if let Some(entry) = guard.get(id) {
                    let _ = entry.cmd_tx.send(WorkerCommand::ManualSync);
                    entry.interrupt.notify_one();
                }
            }
            None => {
                for entry in guard.values() {
                    let _ = entry.cmd_tx.send(WorkerCommand::ManualSync);
                    entry.interrupt.notify_one();
                }
            }
        }
    }

    /// Hot-reloads an account worker after connection, sync interval, or folder mapping changes.
    pub async fn reload_account(&self, account_id: &AccountId, sync_now: bool) {
        let guard = self.workers.lock().await;
        if let Some(entry) = guard.get(account_id) {
            let _ = entry.cmd_tx.send(WorkerCommand::ReloadConfig { sync_now });
            entry.interrupt.notify_one();
        }
    }

    /// Stops and joins the worker for `account_id`, dropping all IMAP connections before account removal.
    pub async fn stop_and_join_account(&self, account_id: &AccountId) {
        let entry = {
            let mut guard = self.workers.lock().await;
            guard.remove(account_id)
        };
        if let Some(entry) = entry {
            entry.cancelled.store(true, Ordering::SeqCst);
            let _ = entry.cmd_tx.send(WorkerCommand::Shutdown);
            entry.interrupt.notify_waiters();
            let _ = entry.handle.await;
        }
    }

    /// Acquires the 1-permit interactive priority slot for `account_id` (used by on-demand fetches).
    pub async fn acquire_priority_slot(
        &self,
        account_id: &AccountId,
    ) -> Result<OwnedSemaphorePermit, CoreError> {
        let sem = {
            let guard = self.workers.lock().await;
            guard.get(account_id).map(|e| Arc::clone(&e.priority_slot))
        };
        let Some(sem) = sem else {
            return Err(CoreError::Validation("Account worker not running"));
        };
        sem.acquire_owned().await.map_err(|_| CoreError::Runtime {
            op: "acquire_priority_slot",
            reason: "priority_slot_closed",
        })
    }

    /// Returns `(available_bg_permits, available_priority_permits)` for testing socket budgets.
    #[cfg(test)]
    pub async fn socket_permits_snapshot(&self, account_id: &AccountId) -> Option<(usize, usize)> {
        let guard = self.workers.lock().await;
        guard.get(account_id).map(|e| {
            (
                e.bg_sockets.available_permits(),
                e.priority_slot.available_permits(),
            )
        })
    }

    /// Stops and joins every running `AccountWorker` during graceful shutdown.
    pub async fn shutdown_all(&self) {
        let entries: Vec<WorkerEntry> = {
            let mut guard = self.workers.lock().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        for entry in &entries {
            entry.cancelled.store(true, Ordering::SeqCst);
            let _ = entry.cmd_tx.send(WorkerCommand::Shutdown);
            entry.interrupt.notify_waiters();
        }
        for entry in entries {
            let _ = entry.handle.await;
        }
    }
}

struct WorkerContext {
    account_id: AccountId,
    paths: AppPaths,
    store: Arc<Mutex<Option<SqliteStore>>>,
    keyring_edit_lock: Arc<Mutex<()>>,
    credentials: Arc<dyn CredentialStore>,
    imap: Arc<dyn ImapBackend>,
    control_tx: mpsc::UnboundedSender<CoreEvent>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
    timing: SyncTimingConfig,
    interrupt: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    bg_sockets: Arc<Semaphore>,
}

impl WorkerContext {
    fn emit_status(
        &self,
        connectivity: SyncConnectivity,
        initial_sync_completed: bool,
        missing_credentials: bool,
    ) {
        let _ = self.refresh_tx.send(RefreshSignal::SyncStatusChanged(SyncStatus {
            account_id: self.account_id.clone(),
            connectivity,
            pending_ops_count: 0,
            initial_sync_completed,
            missing_credentials,
        }));
    }

    async fn load_account_and_init_flag(&self) -> Result<Option<(AccountSummary, bool)>, CoreError> {
        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return Ok(None);
        };
        let Some(summary) = store.load_account_summary(&self.account_id).await? else {
            return Ok(None);
        };
        let initial_done = store.is_initial_sync_completed(&self.account_id).await?;
        Ok(Some((summary, initial_done)))
    }
}

async fn run_account_worker(ctx: WorkerContext, mut cmd_rx: mpsc::UnboundedReceiver<WorkerCommand>) {
    let mut backoff = ctx.timing.initial_backoff;
    let mut idle_session: Option<(Box<dyn ImapSyncSession>, OwnedSemaphorePermit)> = None;
    let mut initial_boot = true;
    let mut run_sync_immediately = false;
    let mut missing_credentials_paused = false;

    loop {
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
                match wait_for_backoff_or_command(&mut cmd_rx, backoff).await {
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

        if initial_boot {
            initial_boot = false;
            if summary.sync_interval != SyncInterval::Manual {
                run_sync_immediately = true;
            }
        }

        // If paused on missing credentials, wait indefinitely for ReloadConfig / ManualSync / Shutdown.
        if missing_credentials_paused {
            match cmd_rx.recv().await {
                Some(WorkerCommand::Shutdown) | None => break,
                Some(WorkerCommand::ManualSync) => {
                    backoff = ctx.timing.initial_backoff;
                    missing_credentials_paused = false;
                    run_sync_immediately = true;
                }
                Some(WorkerCommand::ReloadConfig { sync_now }) => {
                    backoff = ctx.timing.initial_backoff;
                    missing_credentials_paused = false;
                    if sync_now {
                        run_sync_immediately = true;
                    }
                }
            }
            continue;
        }

        // If configured as Manual and no explicit ManualSync / remap sync is requested, pause cleanly.
        if summary.sync_interval == SyncInterval::Manual && !run_sync_immediately {
            if let Some((sess, permit)) = idle_session.take() {
                let _ = sess.logout().await;
                drop(permit);
            }
            ctx.emit_status(SyncConnectivity::ManualPaused, initial_done, false);
            match cmd_rx.recv().await {
                Some(WorkerCommand::Shutdown) | None => break,
                Some(WorkerCommand::ManualSync) => {
                    backoff = ctx.timing.initial_backoff;
                    run_sync_immediately = true;
                }
                Some(WorkerCommand::ReloadConfig { sync_now }) => {
                    backoff = ctx.timing.initial_backoff;
                    run_sync_immediately = sync_now;
                }
            }
            continue;
        }

        if run_sync_immediately {
            run_sync_immediately = false;
            ctx.emit_status(SyncConnectivity::Syncing, initial_done, false);

            match execute_sync_cycle(&ctx, &summary).await {
                Ok(cycle) => {
                    backoff = ctx.timing.initial_backoff;
                    let final_conn = if summary.sync_interval == SyncInterval::Manual {
                        SyncConnectivity::ManualPaused
                    } else {
                        SyncConnectivity::Online
                    };
                    ctx.emit_status(final_conn, cycle.initial_sync_completed, false);

                    // Coalesce any commands that arrived while this sync was in-flight.
                    let mut coalesced_resync = false;
                    let mut reloaded = false;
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
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, true);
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
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, false);

                    if summary.sync_interval == SyncInterval::Manual {
                        backoff = ctx.timing.initial_backoff;
                        match cmd_rx.recv().await {
                            Some(WorkerCommand::Shutdown) | None => break,
                            Some(WorkerCommand::ManualSync) => {
                                run_sync_immediately = true;
                            }
                            Some(WorkerCommand::ReloadConfig { sync_now }) => {
                                run_sync_immediately = sync_now;
                            }
                        }
                        continue;
                    }

                    match wait_for_backoff_or_command(&mut cmd_rx, backoff).await {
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
                    ctx.emit_status(SyncConnectivity::Offline, initial_done, false);
                    match wait_for_backoff_or_command(&mut cmd_rx, backoff).await {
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

async fn wait_for_backoff_or_command(
    cmd_rx: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    backoff: Duration,
) -> BackoffWake {
    tokio::select! {
        _ = tokio::time::sleep(backoff) => BackoffWake::Elapsed,
        cmd = cmd_rx.recv() => match cmd {
            Some(WorkerCommand::Shutdown) | None => BackoffWake::Shutdown,
            Some(WorkerCommand::ManualSync) => BackoffWake::SyncNow,
            Some(WorkerCommand::ReloadConfig { sync_now: true }) => BackoffWake::SyncNow,
            Some(WorkerCommand::ReloadConfig { sync_now: false }) => BackoffWake::ReloadOnly,
        }
    }
}

struct SyncCycleResult {
    initial_sync_completed: bool,
    idle_session: Option<(Box<dyn ImapSyncSession>, OwnedSemaphorePermit)>,
}

async fn execute_sync_cycle(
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

    let now_ms = Timestamp::now().as_millisecond();
    let since_imap = format_imap_since_date(now_ms.saturating_sub(SYNC_WINDOW_MS));
    let mut any_changes = false;
    let mut inbox_synced = false;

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
                continue;
            }
        };

        let uidvalidity_changed =
            cursor.uidvalidity.is_some() && cursor.uidvalidity != Some(selected.uidvalidity);
        if uidvalidity_changed {
            let guard = ctx.store.lock().await;
            if let Some(store) = guard.as_ref() {
                store
                    .clear_folder_messages_for_uidvalidity_reset(
                        &ctx.account_id,
                        &cursor.remote_folder_name,
                    )
                    .await?;
            }
            any_changes = true;
        }

        let all_uids = session.uid_search_all().await?;
        let recent_set: HashSet<u32> = session
            .uid_search_since(&since_imap)
            .await?
            .into_iter()
            .collect();

        let last_uid_cutoff = if !uidvalidity_changed && cursor.uidvalidity == Some(selected.uidvalidity) {
            cursor.last_synced_uid.unwrap_or(0)
        } else {
            0
        };

        let new_uids: Vec<u32> = all_uids
            .into_iter()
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
                ingest_batch_with_blobs(ctx, oversized_parsed).await?;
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
                    ingest_batch_with_blobs(ctx, parsed).await?;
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
                ingest_batch_with_blobs(ctx, parsed).await?;
                any_changes = true;
            }
        }

        // 4c. Persist folder cursor.
        let guard = ctx.store.lock().await;
        if let Some(store) = guard.as_ref() {
            store
                .update_folder_sync_cursor(
                    &ctx.account_id,
                    cursor.standard_folder,
                    selected.uidvalidity,
                    max_seen_uid,
                    uidvalidity_changed,
                )
                .await?;
        }
        if cursor.standard_folder == crate::domain::StandardFolder::Inbox {
            inbox_synced = true;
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
    })
}

/// Persists inline `cid:` blobs via Copy-Commit-Sweep BEFORE the SQLite `BEGIN IMMEDIATE` commit,
/// skipping already-`Cached` UIDs and using `existing_msg_id` for `HeadersOnly -> Cached` upgrades,
/// cleans up newly written blobs on DB rollback, and emits lossless `CoreEvent::ThreadMerged`.
async fn ingest_batch_with_blobs(
    ctx: &WorkerContext,
    batch: Vec<ParsedMessage>,
) -> Result<(), CoreError> {
    if batch.is_empty() {
        return Ok(());
    }

    // Resolve existing `(message_id, body_state)` before writing inline blobs so:
    // - already-Cached UIDs skip duplicate blob writes, and
    // - HeadersOnly -> Cached upgrades write inline blobs under `existing_msg_id`.
    let existing_by_uid = {
        let first = &batch[0];
        let uids: Vec<u32> = batch.iter().map(|m| m.uid).collect();
        let guard = ctx.store.lock().await;
        match guard.as_ref() {
            Some(store) => {
                store
                    .lookup_existing_messages_by_uid(
                        &ctx.account_id,
                        &first.remote_folder_name,
                        first.uidvalidity,
                        &uids,
                    )
                    .await?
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
                Some((_, super::ingest::BodyState::Cached)) => return Vec::new(),
                Some((existing_id, super::ingest::BodyState::HeadersOnly)) => existing_id.clone(),
                None => msg.message_id.clone(),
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
            Ok(())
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

/// Formats a UTC millisecond timestamp into RFC 3501 IMAP `date` format (`DD-Mon-YYYY`).
pub fn format_imap_since_date(ts_ms: i64) -> String {
    let ts = Timestamp::from_millisecond(ts_ms).unwrap_or_else(|_| Timestamp::now());
    let dt = jiff::tz::Offset::UTC.to_datetime(ts);
    let month = match dt.month() {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    };
    format!("{:02}-{}-{:04}", dt.day(), month, dt.year())
}
