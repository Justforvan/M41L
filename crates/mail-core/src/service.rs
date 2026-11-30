//! Asynchronous `CoreHandle` coordinating UI requests, lossless control events, and coalesced refreshes.

use tokio::sync::{Mutex, broadcast, mpsc};

use crate::domain::AppSnapshot;
use crate::error::CoreError;
use crate::storage_paths::AppPaths;
use crate::store::{ReadPool, SqliteStore};

/// Lossless control events delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    SnapshotReady,
}

/// Coalesced refresh signals delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSignal {
    SnapshotChanged,
}

/// Async handle bridging `mail-ui` MVU messages with local SQLite storage.
pub struct CoreHandle {
    paths: AppPaths,
    read_pool: ReadPool,
    store: Mutex<Option<SqliteStore>>,
    control_tx: mpsc::UnboundedSender<CoreEvent>,
    control_rx: Mutex<Option<mpsc::UnboundedReceiver<CoreEvent>>>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
}

impl CoreHandle {
    /// Boots the local SQLite store, cleans stale `tmp/` artifacts, and builds `CoreHandle`.
    pub async fn boot(paths: AppPaths) -> Result<Self, CoreError> {
        let store = SqliteStore::open(paths.clone()).await?;
        let _ = paths.purge_tmp_dir()?;
        let read_pool = store.read_pool().clone();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (refresh_tx, _) = broadcast::channel(64);
        let _ = control_tx.send(CoreEvent::SnapshotReady);

        Ok(Self {
            paths,
            read_pool,
            store: Mutex::new(Some(store)),
            control_tx,
            control_rx: Mutex::new(Some(control_rx)),
            refresh_tx,
        })
    }

    /// Returns the resolved storage paths owned by this core instance.
    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    /// Queries the current UI snapshot on the read-only SQLite pool.
    pub async fn snapshot(&self) -> Result<AppSnapshot, CoreError> {
        self.read_pool
            .read("core_snapshot", crate::store::load_snapshot_sync)
            .await
    }

    /// Claims the lossless control-event receiver for the UI subscription.
    pub async fn take_control_receiver(&self) -> Option<mpsc::UnboundedReceiver<CoreEvent>> {
        self.control_rx.lock().await.take()
    }

    /// Subscribes to coalesced refresh notifications.
    pub fn subscribe_refresh(&self) -> broadcast::Receiver<RefreshSignal> {
        self.refresh_tx.subscribe()
    }

    /// Emits a coalesced refresh signal to active UI subscribers.
    pub fn notify_refresh(&self, signal: RefreshSignal) {
        let _ = self.refresh_tx.send(signal);
    }

    /// Gracefully checkpoints SQLite WAL (`TRUNCATE`), closes handles, and cleans `tmp/`.
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        let store = self.store.lock().await.take();
        let _ = self.control_tx.is_closed();
        match store {
            Some(store) => store.shutdown().await,
            None => Ok(()),
        }
    }
}
