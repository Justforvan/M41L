//! Supervised per-account `AccountWorker` with `<= 2` background + `1` priority socket cap,
//! `<= 25m` IDLE cycling, polling fallback, `Manual` pause, `5s -> 60s` backoff, and `NoEntry` pause.

mod cycle;
mod replay;
mod wait;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::credentials::CredentialStore;
use crate::domain::{AccountId, AccountSummary, SyncConnectivity, SyncStatus};
use crate::error::CoreError;
use crate::net::ImapBackend;
use crate::ports::NotifierSlot;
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
    WakePendingOps,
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
    notifier: Arc<NotifierSlot>,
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
        notifier: Arc<NotifierSlot>,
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
            notifier,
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
            notifier: Arc::clone(&self.notifier),
            timing: self.timing,
            interrupt: Arc::clone(&interrupt),
            cancelled: Arc::clone(&cancelled),
            bg_sockets: Arc::clone(&bg_sockets),
        };

        let handle = tokio::spawn(wait::run_account_worker(ctx, cmd_rx));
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

    /// Wakes an `AccountWorker` after optimistic triage enqueues `pending_ops`. Online workers
    /// sync (and replay) immediately; offline (backoff), manual-paused, or missing-credentials
    /// workers only re-emit their current status with a fresh `pending_ops_count`.
    pub async fn wake_account(&self, account_id: &AccountId) {
        let guard = self.workers.lock().await;
        if let Some(entry) = guard.get(account_id) {
            let _ = entry.cmd_tx.send(WorkerCommand::WakePendingOps);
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
    notifier: Arc<NotifierSlot>,
    timing: SyncTimingConfig,
    interrupt: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    bg_sockets: Arc<Semaphore>,
}

impl WorkerContext {
    /// Emits `SyncStatusChanged` carrying the real queued `pending_ops` count (`0` on read error).
    async fn emit_status(
        &self,
        connectivity: SyncConnectivity,
        initial_sync_completed: bool,
        missing_credentials: bool,
    ) {
        let pending_ops_count = self.pending_ops_count().await;
        let _ = self
            .refresh_tx
            .send(RefreshSignal::SyncStatusChanged(SyncStatus {
                account_id: self.account_id.clone(),
                connectivity,
                pending_ops_count,
                initial_sync_completed,
                missing_credentials,
            }));
    }

    async fn pending_ops_count(&self) -> u64 {
        let guard = self.store.lock().await;
        let Some(store) = guard.as_ref() else {
            return 0;
        };
        match store.count_pending_ops(&self.account_id).await {
            Ok(count) => count,
            Err(err) => {
                tracing::warn!(
                    target: "mail_core::sync",
                    account_id = %self.account_id,
                    error = %err,
                    "count_pending_ops_failed"
                );
                0
            }
        }
    }

    async fn load_account_and_init_flag(
        &self,
    ) -> Result<Option<(AccountSummary, bool)>, CoreError> {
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
