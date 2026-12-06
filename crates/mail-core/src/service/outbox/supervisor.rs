use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Mutex, broadcast, mpsc};

use super::worker::run_outbox_worker;
use super::{OUTBOX_JOIN_TIMEOUT, OutboxCommand, OutboxEntry, OutboxWorkerContext};
use crate::credentials::CredentialStore;
use crate::domain::{AccountId, OutboxId};
use crate::net::SmtpBackend;
use crate::service::RefreshSignal;
use crate::storage_paths::AppPaths;
use crate::store::SqliteStore;
use crate::sync::SyncSupervisor;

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
            let mut handle = entry.handle;
            if tokio::time::timeout(OUTBOX_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        self.smtp.drop_account(account_id);
    }

    /// Clears the removal stop marker and resubmits Pending rows when Step 2 fails and the
    /// account continues to exist.
    pub async fn resume_account(&self, account_id: &AccountId) {
        // Recover before clearing the stop marker so a concurrently dispatched send cannot be swept.
        let (sending_before, recovered) = {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                return;
            };
            let sending_before = store
                .read_pool()
                .read("count_stranded_sending_outbox", {
                    let acct = account_id.clone();
                    move |conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM outbox_items \
                             WHERE account_id = ?1 AND state = 'sending'",
                            rusqlite::params![acct.as_str()],
                            |row| row.get::<_, i64>(0),
                        )
                    }
                })
                .await
                .unwrap_or(0);
            (
                sending_before,
                store.recover_stranded_sending_outbox(account_id).await,
            )
        };
        match recovered {
            Ok(reconciled) => {
                let changed = sending_before > 0 || !reconciled.is_empty();
                for outbox_id in reconciled {
                    let paths = self.paths.clone();
                    let acct = account_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        paths.purge_outbox_blobs(&acct, &outbox_id)
                    })
                    .await;
                }
                if changed {
                    let _ = self.refresh_tx.send(RefreshSignal::SnapshotChanged);
                }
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
            let mut handle = entry.handle;
            if tokio::time::timeout(OUTBOX_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
    }
}
